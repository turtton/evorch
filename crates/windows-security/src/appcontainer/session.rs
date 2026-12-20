//! One blocking owner keeps the verified profile, project and Job together.
//! A caller can receive pipes and a stop handle, never a raw child or token.
use super::{
    process::{Program, Suspended},
    profile::Profile,
    shell::Shell,
    snapshot::{Limits, Project},
    token::Package,
};
use crate::{denied, job::ProcessGroup};
use std::{ffi::OsStr, io, os::windows::io::AsHandle, path::Path, time::Duration};

pub struct Pipes {
    pub input: io::PipeWriter,
    pub output: io::PipeReader,
    pub error: io::PipeReader,
    pub group: ProcessGroup,
}

struct Resources {
    profile: Profile,
    project: Project,
    shell: Shell,
}

impl Resources {
    fn close(self) -> io::Result<()> {
        drop(self.shell);
        let project = self.project.close();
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
    process: Option<Suspended>,
    control: Option<ProcessGroup>,
    resumed: bool,
}

/// The leader and every Job member are gone. File cleanup is distinct
/// from the proof needed to retire the spawn ledger entry.
pub struct Retired {
    pub cleanup: io::Result<()>,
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
            process: None,
            control: None,
            resumed: false,
        })
    }

    pub fn start(&mut self, script: &OsStr) -> io::Result<Pipes> {
        if self.process.is_some() {
            return Err(denied());
        }
        let Some(Resources { project, shell, .. }) = self.resources.as_ref() else {
            return Err(denied());
        };
        let (stdin, input) = io::pipe()?;
        let (output, stdout) = io::pipe()?;
        let (error, stderr) = io::pipe()?;
        let child = self.process.insert(Suspended::create(
            &project.stage,
            Program::Script(shell, script),
            &stdin,
            &stdout,
            &stderr,
        )?);
        child.verify(&project.stage)?;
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

    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        if !self.resumed {
            return Err(denied());
        }
        self.process.as_ref().ok_or_else(denied)?.wait(timeout)
    }

    pub fn retire(mut self) -> io::Result<Retired> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<Retired> {
        let proof = self.process.as_ref().map_or(Ok(()), Suspended::retire);
        if let Some(group) = self.control.take() {
            group.release();
        }
        drop(self.process.take());
        let resources = self.resources.take().ok_or_else(denied)?;
        if let Err(error) = proof {
            // Never remove resources that a still-running process may use.
            resources.defer();
            return Err(error);
        }
        Ok(Retired {
            cleanup: resources.close(),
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
