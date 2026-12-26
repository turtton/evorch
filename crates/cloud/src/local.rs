//! The local test provider: environments are directories on this machine and exec runs
//! host processes.
//!
//! **This is not isolation.** A command can reach everything this process can. It exists so
//! that the provider contract can be tested, is compiled only with `test-support`, and no
//! configuration can select it. Its state lives in the instance and is not restored: what an
//! earlier instance left below the same root is never adopted.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use sandbox::ledger::{ChildKind, SpawnLedger};
use sandbox::owned::{OwnedChild, OwnedCommand, OwnedGroup};
use tokio::sync::watch;

use crate::{
    Capabilities, Capability, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvState, EnvironmentId, EnvironmentInfo, ExecControl, ExecOutcome, ExecSpec, ExecStream,
    MachineCheck, Op, ProviderKind, SpendLimit, UsageQuery, UsageReport,
};

/// What the provider reports, and test fixtures.
#[derive(Debug, Clone)]
pub struct LocalOptions {
    pub capabilities: Capabilities,
    pub spend_limit: SpendLimit,
    pub usage: UsageReport,
    /// A directory put in front of `PATH` for every exec, to replace a tool in a test.
    pub path_prefix: Option<PathBuf>,
}

impl Default for LocalOptions {
    fn default() -> Self {
        Self {
            capabilities: Capabilities {
                fork: true,
                readable_spend_limit: true,
                usage_api: true,
                egress_control: false,
            },
            spend_limit: SpendLimit::NotReported,
            usage: UsageReport::default(),
            path_prefix: None,
        }
    }
}

struct Environment {
    state: EnvState,
    /// The current generation. Ending it kills every exec that subscribed to it, and each
    /// holds its receiver until its process is reaped.
    running: watch::Sender<()>,
    /// Checkpoints numbered so far, including any whose copy failed.
    checkpoints: u64,
    /// Those whose copy completed, which alone can be forked.
    completed: BTreeSet<CheckpointId>,
}

impl Environment {
    fn new() -> Self {
        Self {
            state: EnvState::Awake,
            running: watch::channel(()).0,
            checkpoints: 0,
            completed: BTreeSet::new(),
        }
    }
}

pub struct LocalProvider {
    root: PathBuf,
    options: LocalOptions,
    ledger: SpawnLedger,
    environments: Mutex<BTreeMap<EnvironmentId, Environment>>,
    /// Serialises the control operations, which copy and remove directories.
    control: tokio::sync::Mutex<()>,
}

impl LocalProvider {
    /// A provider that keeps its environments below `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, options: LocalOptions) -> Self {
        Self {
            root: root.into(),
            options,
            ledger: SpawnLedger::new(),
            environments: Mutex::new(BTreeMap::new()),
            control: tokio::sync::Mutex::new(()),
        }
    }

    /// The workspace directory of an environment.
    #[must_use]
    pub fn workspace(&self, env: &EnvironmentId) -> PathBuf {
        self.home(env).join("workspace")
    }

    fn environment_dir(&self, env: &EnvironmentId) -> PathBuf {
        self.root.join("envs").join(env.as_str())
    }

    fn home(&self, env: &EnvironmentId) -> PathBuf {
        self.environment_dir(env).join("home")
    }

    fn checkpoint_dir(&self, env: &EnvironmentId) -> PathBuf {
        self.root.join("checkpoints").join(env.as_str())
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<EnvironmentId, Environment>> {
        self.environments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn require(&self, capability: Capability) -> Result<(), CloudError> {
        let capabilities = self.options.capabilities;
        let supported = match capability {
            Capability::Fork => capabilities.fork,
            Capability::ReadableSpendLimit => capabilities.readable_spend_limit,
            Capability::UsageApi => capabilities.usage_api,
            Capability::EgressControl => capabilities.egress_control,
        };
        if supported {
            Ok(())
        } else {
            Err(CloudError::Unsupported { capability })
        }
    }

    /// Only an identifier this instance created is ever used to build a path.
    fn known(&self, env: &EnvironmentId, op: Op) -> Result<(), CloudError> {
        if self.lock().contains_key(env) {
            Ok(())
        } else {
            Err(CloudError::NotFound { op })
        }
    }

    /// Adds an environment, its home copied from `source` if given. Callers hold `control`.
    async fn add(
        &self,
        spec: &CreateSpec,
        source: Option<PathBuf>,
        op: Op,
    ) -> Result<EnvironmentInfo, CloudError> {
        let id = EnvironmentId::new(spec.name.as_str());
        if self.lock().contains_key(&id) {
            return Err(CloudError::AlreadyExists { op });
        }
        let (dir, checkpoints) = (self.environment_dir(&id), self.checkpoint_dir(&id));
        let claimed = dir.clone();
        blocking(op, move || claim(&claimed, &checkpoints))
            .await
            .map_err(|error| match error {
                CloudError::Io { source, .. } if source.kind() == io::ErrorKind::AlreadyExists => {
                    CloudError::AlreadyExists { op }
                }
                other => other,
            })?;
        let home = self.home(&id);
        blocking(op, move || {
            let filled = source
                .map_or(Ok(()), |source| copy_tree(&source, &home))
                .and_then(|()| std::fs::create_dir_all(home.join("workspace")));
            if filled.is_err() {
                // Best effort: the name stays taken if this fails too.
                let _ = remove_tree(&dir);
            }
            filled
        })
        .await?;
        self.lock().insert(id.clone(), Environment::new());
        Ok(info(id, EnvState::Awake))
    }

    /// Sets the state and ends the exec generation, returning once its processes are reaped.
    async fn end_execs(
        &self,
        env: &EnvironmentId,
        state: EnvState,
        op: Op,
    ) -> Result<(), CloudError> {
        let running = {
            let mut environments = self.lock();
            let environment = environments
                .get_mut(env)
                .ok_or(CloudError::NotFound { op })?;
            environment.state = state;
            std::mem::replace(&mut environment.running, watch::channel(()).0)
        };
        running.send_replace(());
        running.closed().await;
        Ok(())
    }
}

fn info(id: EnvironmentId, state: EnvState) -> EnvironmentInfo {
    EnvironmentInfo {
        id,
        state,
        machine: MachineCheck::Verified,
    }
}

async fn blocking(
    op: Op,
    work: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(), CloudError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .map_err(|source| CloudError::Io { op, source })
}

/// Takes `dir` for a new environment, refusing an area that is already there.
fn claim(dir: &Path, checkpoints: &Path) -> io::Result<()> {
    if checkpoints.try_exists()? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir(dir)
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[async_trait]
impl CloudProvider for LocalProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Local
    }

    fn capabilities(&self) -> Capabilities {
        self.options.capabilities
    }

    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        let _control = self.control.lock().await;
        self.add(spec, None, Op::Create).await
    }

    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        self.require(Capability::Fork)?;
        let _control = self.control.lock().await;
        let completed = self
            .lock()
            .get(&from.environment)
            .is_some_and(|environment| environment.completed.contains(&from.checkpoint));
        if !completed {
            return Err(CloudError::NotFound { op: Op::Fork });
        }
        let source = self
            .checkpoint_dir(&from.environment)
            .join(from.checkpoint.as_str());
        self.add(spec, Some(source), Op::Fork).await
    }

    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        _comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        self.require(Capability::Fork)?;
        let _control = self.control.lock().await;
        let number = {
            let mut environments = self.lock();
            let environment = environments
                .get_mut(env)
                .ok_or(CloudError::NotFound { op: Op::Checkpoint })?;
            environment.checkpoints += 1;
            environment.checkpoints
        };
        let id = CheckpointId::new(format!("cp-{number}"));
        let (home, target) = (self.home(env), self.checkpoint_dir(env).join(id.as_str()));
        blocking(Op::Checkpoint, move || copy_tree(&home, &target)).await?;
        if let Some(environment) = self.lock().get_mut(env) {
            environment.completed.insert(id.clone());
        }
        Ok(id)
    }

    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        let _control = self.control.lock().await;
        self.end_execs(env, EnvState::Asleep, Op::Sleep).await
    }

    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        let _control = self.control.lock().await;
        let mut environments = self.lock();
        let environment = environments
            .get_mut(env)
            .ok_or(CloudError::NotFound { op: Op::Wake })?;
        environment.state = EnvState::Awake;
        Ok(())
    }

    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        let _control = self.control.lock().await;
        self.end_execs(env, EnvState::Transitioning, Op::Destroy)
            .await?;
        let (dir, checkpoints) = (self.environment_dir(env), self.checkpoint_dir(env));
        blocking(Op::Destroy, move || {
            remove_tree(&dir)?;
            remove_tree(&checkpoints)
        })
        .await?;
        self.lock().remove(env);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        Ok(self
            .lock()
            .iter()
            .map(|(id, environment)| info(id.clone(), environment.state))
            .collect())
    }

    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError> {
        self.require(Capability::UsageApi)?;
        let mut report = self.options.usage.clone();
        if let Some(env) = &query.environment {
            self.known(env, Op::Usage)?;
            report.entries.retain(|entry| &entry.environment == env);
        }
        Ok(report)
    }

    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        self.require(Capability::ReadableSpendLimit)?;
        self.known(env, Op::SpendLimit)?;
        Ok(self.options.spend_limit)
    }

    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        let io_error = |source| CloudError::Io {
            op: Op::Exec,
            source,
        };
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            self.options
                .path_prefix
                .clone()
                .into_iter()
                .chain(std::env::split_paths(&inherited)),
        )
        .map_err(|error| io_error(io::Error::other(error)))?;

        // Held across the spawn, so that sleep or destroy either sees this exec's
        // subscription or refuses it.
        let environments = self.lock();
        let environment = environments
            .get(env)
            .ok_or(CloudError::NotFound { op: Op::Exec })?;
        if environment.state != EnvState::Awake {
            return Err(CloudError::NotAwake { op: Op::Exec });
        }
        let mut cwd = self.workspace(env);
        if let Some(relative) = spec.cwd() {
            cwd.push(relative.as_str());
        }
        let mut command = OwnedCommand::new(&spec.argv()[0]);
        command
            .args(&spec.argv()[1..])
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.home(env))
            .envs(spec.envs().iter().map(|(name, value)| (name, value)))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let admission = self.ledger.admit().map_err(|e| io_error(e.into()))?;
        let mut child = OwnedChild::spawn_in(
            &admission,
            ChildKind::CloudProvider,
            Some(env.as_str()),
            &mut command,
        )
        .map_err(io_error)?;
        let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
            return Err(io_error(io::Error::other("missing exec pipes")));
        };
        let group = child.group().clone();
        let mut generation = environment.running.subscribe();
        drop(environments);

        let (outcome, done) = watch::channel(None);
        tokio::spawn(async move {
            let ended = tokio::select! {
                status = child.wait() => Some(status),
                _ = generation.changed() => None,
            };
            let status = match ended {
                Some(status) => status,
                None => child.kill_and_wait().await,
            };
            let code = status.ok().and_then(|status| status.code());
            outcome.send_replace(Some(match code.and_then(|code| u8::try_from(code).ok()) {
                Some(code) => ExecOutcome::Exited(code),
                None => ExecOutcome::TransportEnded,
            }));
            // Reaped: only now may the generation be seen as ended.
            drop(generation);
        });
        Ok(ExecStream {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            control: Box::new(LocalControl {
                group,
                done,
                killed: false,
            }),
        })
    }
}

struct LocalControl {
    group: OwnedGroup,
    done: watch::Receiver<Option<ExecOutcome>>,
    killed: bool,
}

#[async_trait]
impl ExecControl for LocalControl {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        let outcome = self
            .done
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|value| *value)
            .unwrap_or(ExecOutcome::TransportEnded);
        Ok(match outcome {
            ExecOutcome::TransportEnded if self.killed => ExecOutcome::Killed,
            other => other,
        })
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        if self.done.borrow().is_none() {
            self.killed = true;
            self.group.kill().map_err(|source| CloudError::Io {
                op: Op::Exec,
                source,
            })?;
        }
        Ok(())
    }
}

impl Drop for LocalControl {
    fn drop(&mut self) {
        // A no-op once the process is reaped.
        let _ = self.group.kill();
    }
}
