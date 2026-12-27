//! A provider wrapper for the tests of this crate (feature `test-support`): it records every
//! exec and can lose or alter the answer of chosen ones. An upload goes through the default
//! implementation, so its own execs are recorded and interfered with as well.

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentInfo, ExecControl, ExecOutcome, ExecSpec, ExecStream, Op,
    ProviderKind, SpendLimit, UsageQuery, UsageReport,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What happens to a matching exec. Only for commands that do not read their input.
#[derive(Clone)]
pub enum Interference {
    /// Not run; the caller learns that the outcome is unknown.
    Unsent,
    /// Runs to its end; the caller learns that the outcome is unknown.
    LostAnswer,
    /// Answers something unexpected, after running if `run`.
    Garbled { run: bool },
    /// Runs to its end, then calls the closure before the caller sees the answer.
    Then(Arc<dyn Fn() + Send + Sync>),
}

struct Rule {
    /// Every one must occur in some argument.
    pattern: Vec<String>,
    interference: Interference,
}

/// Records and interferes; everything else goes to the wrapped provider.
pub struct Instrumented<P> {
    inner: P,
    execs: Mutex<Vec<ExecSpec>>,
    rules: Mutex<Vec<Rule>>,
    lose_exits: AtomicBool,
}

impl<P: CloudProvider> Instrumented<P> {
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            execs: Mutex::new(Vec::new()),
            rules: Mutex::new(Vec::new()),
            lose_exits: AtomicBool::new(false),
        }
    }

    pub fn inner(&self) -> &P {
        &self.inner
    }

    /// Every exec asked for so far.
    pub fn execs(&self) -> Vec<ExecSpec> {
        self.execs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn clear(&self) {
        self.execs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub fn interfere(&self, pattern: &[&str], interference: Interference) {
        self.rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Rule {
                pattern: pattern.iter().map(|part| (*part).to_owned()).collect(),
                interference,
            });
    }

    /// From now on no exec proves how it ended.
    pub fn lose_exits(&self) {
        self.lose_exits.store(true, Ordering::SeqCst);
    }
}

struct Ended(ExecOutcome);

#[async_trait]
impl ExecControl for Ended {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        Ok(self.0)
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        Ok(())
    }
}

struct Unproven(Box<dyn ExecControl>);

#[async_trait]
impl ExecControl for Unproven {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        self.0.wait().await?;
        Ok(ExecOutcome::TransportEnded)
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        self.0.kill()
    }
}

fn answered(output: Vec<u8>, outcome: ExecOutcome) -> ExecStream {
    ExecStream {
        stdin: Box::new(tokio::io::sink()),
        stdout: Box::new(Cursor::new(output)),
        control: Box::new(Ended(outcome)),
    }
}

async fn to_end(mut stream: ExecStream) -> Result<(Vec<u8>, ExecOutcome), CloudError> {
    let _ = stream.stdin.shutdown().await;
    drop(stream.stdin);
    let mut output = Vec::new();
    stream
        .stdout
        .read_to_end(&mut output)
        .await
        .map_err(|source| CloudError::Io {
            op: Op::Exec,
            source,
        })?;
    Ok((output, stream.control.wait().await?))
}

#[async_trait]
impl<P: CloudProvider> CloudProvider for Instrumented<P> {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    async fn create(&self, spec: &CreateSpec) -> Result<EnvironmentInfo, CloudError> {
        self.inner.create(spec).await
    }

    async fn fork(
        &self,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        self.inner.fork(from, spec).await
    }

    async fn checkpoint(
        &self,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        self.inner.checkpoint(env, comment).await
    }

    async fn sleep(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.sleep(env).await
    }

    async fn wake(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.wake(env).await
    }

    async fn destroy(&self, env: &EnvironmentId) -> Result<(), CloudError> {
        self.inner.destroy(env).await
    }

    async fn list(&self) -> Result<Vec<EnvironmentInfo>, CloudError> {
        self.inner.list().await
    }

    async fn usage(&self, query: &UsageQuery) -> Result<UsageReport, CloudError> {
        self.inner.usage(query).await
    }

    async fn spend_limit(&self, env: &EnvironmentId) -> Result<SpendLimit, CloudError> {
        self.inner.spend_limit(env).await
    }

    async fn exec(&self, env: &EnvironmentId, spec: &ExecSpec) -> Result<ExecStream, CloudError> {
        self.execs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(spec.clone());
        let interference = self
            .rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|rule| {
                rule.pattern
                    .iter()
                    .all(|part| spec.argv().iter().any(|arg| arg.contains(part)))
            })
            .map(|rule| rule.interference.clone());
        let unknown = Err(CloudError::OutcomeUnknown { op: Op::Exec });
        match interference {
            None => {
                let mut stream = self.inner.exec(env, spec).await?;
                if self.lose_exits.load(Ordering::SeqCst) {
                    stream.control = Box::new(Unproven(stream.control));
                }
                Ok(stream)
            }
            Some(Interference::Unsent) => unknown,
            Some(Interference::LostAnswer) => {
                to_end(self.inner.exec(env, spec).await?).await?;
                unknown
            }
            Some(Interference::Garbled { run }) => {
                if run {
                    to_end(self.inner.exec(env, spec).await?).await?;
                }
                Ok(answered(b"garbled\n".to_vec(), ExecOutcome::TransportEnded))
            }
            Some(Interference::Then(then)) => {
                let (output, outcome) = to_end(self.inner.exec(env, spec).await?).await?;
                then();
                Ok(answered(output, outcome))
            }
        }
    }
}
