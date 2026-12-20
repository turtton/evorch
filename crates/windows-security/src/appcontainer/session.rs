//! One blocking owner keeps the verified profile, project and Job together.
//! A caller can receive pipes and a stop handle, never a raw child or token.
use super::{
    process::{Program, Suspended},
    profile::Profile,
    shell::Shell,
    snapshot::{Limits, Project},
    token::Package,
};
use crate::denied;
use std::{ffi::OsStr, io, path::Path, time::Duration};

use crate::job::PipeSession;
pub use crate::job::{Pipes, Retired};

struct Resources {
    profile: Profile,
    project: Project,
    shell: Shell,
}

impl Resources {
    fn close(self, owner: Option<&super::ScratchOwner>) -> io::Result<()> {
        drop(self.shell);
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
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let shell = Shell::installed()?;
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
                shell,
            }),
            job: PipeSession::default(),
            scratch_owner: None,
        })
    }

    pub fn start(&mut self, script: &OsStr) -> io::Result<Pipes> {
        let Some(Resources { project, shell, .. }) = self.resources.as_ref() else {
            return Err(denied());
        };
        self.job.start(
            |input, output, error| {
                Suspended::create(
                    &project.stage,
                    Program::Script(shell, script),
                    input,
                    output,
                    error,
                )
            },
            |child| {
                self.scratch_owner = child.verify(&project.stage)?;
                Ok(())
            },
        )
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
