//! One blocking owner keeps the verified profile, project and Job together.
//! A caller can receive pipes and a stop handle, never a raw child or token.
use super::{
    process::Suspended,
    profile::Profile,
    shell::{Invocation, Pinned},
    snapshot::{Limits, Linked, Project},
    token::Package,
};
use crate::denied;
use std::{io, path::Path, time::Duration};

pub use crate::job::{Pipes, Retired};
use crate::{
    job::{JobSession, ProcessGroup},
    terminal::Master,
};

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

/// Proof of process retirement and the separate, still uncommitted data.
/// Failed cleanup always discards the data.
pub struct RetiredProject {
    pub process: Retired,
    pub edit: io::Result<Option<super::PendingEdit>>,
}

/// Synchronous hooks owned by the launch supervisor. Ordinary cancellation
/// callbacks grant no access outside the supplied project.
pub trait Preparation {
    fn check(&mut self) -> io::Result<()>;

    /// Portable tools can come only from the installation outside the
    /// project, attachments and thread scratch. Deny for all other owners.
    fn authorize_tools(&mut self, _directory: &crate::installation::Directory) -> io::Result<()> {
        Err(denied())
    }

    /// Authorize this exact common Git directory before any lookup. Keep
    /// its full chain pinned through admission and guard revocation when
    /// resuming the Job. The return value is the selected directory ID.
    fn pin_git_common(&mut self, _path: &Path) -> io::Result<(u64, u64)> {
        Err(denied())
    }
}

impl<F: FnMut() -> io::Result<()> + ?Sized> Preparation for F {
    fn check(&mut self) -> io::Result<()> {
        self()
    }
}

pub struct Session {
    resources: Option<Resources>,
    job: JobSession,
    scratch_owner: Option<super::ScratchOwner>,
}

impl Session {
    pub fn prepare(
        parent: &Path,
        source: &Path,
        expected: (u64, u64),
        cwd: &Path,
        mut command: Invocation,
        cpu: Option<crate::job::CpuQuota>,
        preparation: &mut (impl Preparation + ?Sized),
    ) -> io::Result<Self> {
        preparation.check()?;
        // Determine the effective checkout before calculating literal path
        // filters and the root-only Cargo output omission proof.
        let linked = if command.git_checkout() {
            Linked::find(source, expected, cwd, command.branch_status(), preparation)?
        } else {
            None
        };
        let (source, root_id, cwd, limits) = match &linked {
            Some(link) => (
                link.root.as_path(),
                link.id,
                link.cwd.as_path(),
                link.remaining,
            ),
            None => (source, expected, cwd, Limits::default()),
        };
        let check = &mut || preparation.check();
        check()?;
        let profile = Profile::new()?;
        let mut prepare = |command: &Invocation| {
            let package = Package::derive(profile.id)?;
            match command.layout(cwd)? {
                None => Project::empty(parent, package),
                Some(mut layout) => {
                    layout.linked = linked.as_ref();
                    Project::for_package(parent, source, root_id, layout, limits, check, package)
                }
            }
        };
        let mut project = match prepare(&command) {
            Ok(project) => project,
            Err(error) => {
                // No process has started. A tagged copy failure retains the
                // original target handle after retirement of the first stage.
                // The second attempt uses the original deadline and profile.
                let output = error.downcast::<super::snapshot::BuildOutput>()?;
                command.omit_target(output.pin)?;
                prepare(&command)?
            }
        };
        project.stage.cpu = cpu;
        let command = command.pin(&mut project.stage, expected, preparation)?;
        Ok(Self {
            resources: Some(Resources {
                profile,
                project,
                command,
            }),
            job: JobSession::default(),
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
            match &command.first.input {
                Some(file) => {
                    Suspended::with_media(stage, command.first.program(), file, output, error)
                }
                None => Suspended::create(stage, command.first.program(), input, output, error),
            }
        };
        if !command.tail.is_empty() {
            self.job.start_pipeline(
                first,
                command.tail.iter().map(|item| item.program()),
                |program, input, output, error, job| {
                    Suspended::in_job(
                        stage,
                        program,
                        input,
                        output,
                        error,
                        job,
                        super::process::Children::Restricted,
                    )
                },
                |producer, consumers| {
                    let owner = producer.verify(stage)?;
                    for consumer in consumers {
                        if consumer.verify(stage)?.is_some() != owner.is_some() {
                            return Err(denied());
                        }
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

    /// A terminal replaces all three streams. A pipeline needs a
    /// separate intermediate pipe and is never reinterpreted by cmd.
    pub fn start_terminal(&mut self, cols: u16, rows: u16) -> io::Result<(ProcessGroup, Master)> {
        let Some(Resources {
            project, command, ..
        }) = self.resources.as_ref()
        else {
            return Err(denied());
        };
        if command.requires_pipes || !command.tail.is_empty() || command.first.input.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows verifiers, Git, pipelines and file input require ordinary pipes",
            ));
        }
        let stage = &project.stage;
        let master = Master::new(cols, rows)?;
        let group = self.job.start_terminal(
            || Suspended::in_terminal(stage, command.first.program(), &master),
            |child| {
                self.scratch_owner = child.verify(stage)?;
                Ok(())
            },
        )?;
        Ok((group, master))
    }

    /// The caller holds spawn admission through registration and resume.
    pub fn resume(&mut self) -> io::Result<()> {
        self.job.resume()
    }

    /// Hold each returned guard across its own ResumeThread only.
    /// The caller keeps the ledger admission across the whole transition.
    pub fn resume_with<G>(&mut self, check: impl FnMut() -> io::Result<G>) -> io::Result<()> {
        self.job.resume_with(check)
    }

    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        self.job.wait(timeout)
    }

    pub fn retire(mut self) -> io::Result<Retired> {
        self.finish(false).map(|outcome| outcome.process)
    }

    /// Collect edits only after every stage exited successfully, the Job
    /// is empty and the profile can be retired. This never writes the host.
    pub fn retire_with_edits(mut self) -> io::Result<RetiredProject> {
        self.finish(true)
    }

    fn finish(&mut self, collect: bool) -> io::Result<RetiredProject> {
        let successful = collect && matches!(self.wait(Duration::ZERO), Ok(0));
        let owner = self.scratch_owner.as_ref().filter(|_| self.job.resumed());
        let proof = self.job.finish();
        let mut resources = self.resources.take().ok_or_else(denied)?;
        if let Err(error) = proof {
            // Never remove resources that a still-running process may use.
            resources.defer();
            return Err(error);
        }
        let stage = &mut resources.project.stage;
        let edit = match stage.edits.take() {
            Some((manifest, source)) if successful => manifest.collect(&source),
            _ => Ok(None),
        };
        let cleanup = resources.close(owner);
        Ok(RetiredProject {
            edit: if cleanup.is_ok() { edit } else { Ok(None) },
            process: Retired { cleanup },
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.resources.is_some()
            && let Err(e) = self
                .finish(false)
                .and_then(|retired| retired.process.cleanup)
        {
            eprintln!("could not retire Windows sandbox: {e}");
        }
    }
}

#[cfg(test)]
mod tests;
