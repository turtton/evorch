//! One blocking owner keeps the verified profile, project and Job together.
//! A caller can receive pipes and a stop handle, never a raw child or token.
use super::{
    process::Suspended,
    profile::Profile,
    shell::{Invocation, Pinned},
    snapshot::{Limits, Project},
    token::Package,
};
use crate::denied;
use std::{io, path::Path, time::Duration};

use crate::job::PipeSession;
pub use crate::job::{Pipes, Retired};

struct Resources {
    profile: Profile,
    project: Project,
    command: Pinned,
}

impl Resources {
    fn close(self, owner: Option<&super::ScratchOwner>) -> io::Result<()> {
        drop(self.command);
        let project = self.project.retire(owner);
        let profile = self.profile.close();
        match (project, profile) {
            (Err(x), Err(y)) => Err(io::Error::other(format!(
                "workspace cleanup: {x}, profile cleanup: {y}"
            ))),
            (a, b) => a.and(b),
        }
    }

    fn defer(self) {
        self.project.defer();
        self.profile.defer();
    }
}

pub struct Session {
    resources: Option<Resources>,
    job: PipeSession,
    scratch_owner: Option<super::ScratchOwner>,
}

impl Session {
    pub fn prepare(
        parent: &Path,
        source: &Path,
        expected: (u64, u64),
        cwd: &Path,
        command: Invocation,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let command = command.pin()?;
        let profile = Profile::new()?;
        let package = Package::derive(profile.id)?;
        let project = Project::for_package(
            parent,
            source,
            expected,
            cwd,
            Limits::default(),
            check,
            package,
        )?;
        Ok(Self {
            resources: Some(Resources {
                profile,
                project,
                command,
            }),
            job: PipeSession::default(),
            scratch_owner: None,
        })
    }

    pub fn start(&mut self) -> io::Result<Pipes> {
        let Some(Resources {
            project, command, ..
        }) = self.resources.as_ref()
        else {
            return Err(denied());
        };
        let stage = &project.stage;
        let first = |input: &io::PipeReader, output: &io::PipeWriter, error: &io::PipeWriter| {
            Suspended::create(stage, command.first.program(), input, output, error)
        };
        if let Some(last) = &command.last {
            self.job.start_pipeline(
                first,
                |input, output, error, job| {
                    Suspended::in_job(
                        stage,
                        last.program(),
                        input,
                        output,
                        error,
                        job,
                        super::process::Children::Restricted,
                    )
                },
                |producer, consumer| {
                    let owner = producer.verify(stage)?;
                    if consumer.verify(stage)?.is_some() != owner.is_some() {
                        return Err(denied());
                    }
                    self.scratch_owner = owner;
                    Ok(())
                },
            )
        } else {
            self.job.start(first, |child| {
                self.scratch_owner = child.verify(stage)?;
                Ok(())
            })
        }
    }

    /// The caller holds spawn admission through registration and resume.
    pub fn resume(&mut self) -> io::Result<()> {
        self.job.resume()
    }

    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        self.job.wait(timeout)
    }

    pub fn retire(mut self) -> io::Result<Retired> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<Retired> {
        let owner = self.scratch_owner.as_ref().filter(|_| self.job.resumed());
        let proof = self.job.finish();
        let resources = self.resources.take().ok_or_else(denied)?;
        if let Err(error) = proof {
            // Never remove resources that a still-running process may use.
            resources.defer();
            return Err(error);
        }
        Ok(Retired {
            cleanup: resources.close(owner),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.resources.is_some()
            && let Err(e) = self.finish().and_then(|retired| retired.cleanup)
        {
            eprintln!("could not retire Windows sandbox: {e}");
        }
    }
}

#[cfg(test)]
mod tests;
