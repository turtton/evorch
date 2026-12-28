//! Test support of this crate (feature `test-support`).
//!
//! * [`Instrumented`]: a provider wrapper that records every exec and can lose or alter the
//!   answer of chosen ones. An upload goes through the default implementation, so its own
//!   execs are recorded and interfered with as well.
//! * [`TransportSwitch`]: a provider wrapper that records what is written to an executor
//!   and breaks its streams on demand.
//! * [`PoolProbe`]: what a [`crate::session::SessionPool`] did, and where it can be held.

use std::io::{self, Cursor};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use async_trait::async_trait;
use cloud::{
    Capabilities, CheckpointId, CheckpointRef, CloudError, CloudProvider, CreateSpec,
    EnvironmentId, EnvironmentInfo, ExecControl, ExecOutcome, ExecSpec, ExecStream, Op,
    ProviderKind, SpendLimit, UsageQuery, UsageReport,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::connect::Stdin;
use crate::protocol::{CoreFrame, decode};
pub use crate::session::ProbeEvent;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const EVENTS: usize = ProbeEvent::DieBeforeNotify as usize + 1;

/// Counts what a pool did. A test waits for a count, and can hold the pool at
/// [`ProbeEvent::BeforeFinish`] and [`ProbeEvent::DieBeforeNotify`]; no lock of the pool
/// is held at any point.
pub struct PoolProbe {
    seen: watch::Sender<[usize; EVENTS]>,
    holds: Mutex<Vec<(ProbeEvent, watch::Receiver<()>)>>,
}

impl Default for PoolProbe {
    fn default() -> Self {
        Self {
            seen: watch::channel([0; EVENTS]).0,
            holds: Mutex::default(),
        }
    }
}

/// Arrivals wait while this lives.
#[must_use]
pub struct ProbeHold {
    _release: watch::Sender<()>,
}

impl PoolProbe {
    /// Waits until `event` happened `times` times in all.
    pub async fn reached(&self, event: ProbeEvent, times: usize) {
        let mut seen = self.seen.subscribe();
        let _ = seen.wait_for(|seen| seen[event as usize] >= times).await;
    }

    #[must_use]
    pub fn count(&self, event: ProbeEvent) -> usize {
        self.seen.borrow()[event as usize]
    }

    pub fn hold(&self, event: ProbeEvent) -> ProbeHold {
        let (release, held) = watch::channel(());
        lock(&self.holds).push((event, held));
        ProbeHold { _release: release }
    }

    fn held(&self, event: ProbeEvent) -> Option<watch::Receiver<()>> {
        let mut holds = lock(&self.holds);
        holds.retain(|(_, held)| held.has_changed().is_ok());
        holds
            .iter()
            .find(|(held, _)| *held == event)
            .map(|(_, held)| held.clone())
    }

    pub(crate) fn emit(&self, event: ProbeEvent) {
        self.seen.send_modify(|seen| seen[event as usize] += 1);
    }

    pub(crate) async fn pause(&self, event: ProbeEvent) {
        let held = self.held(event);
        self.emit(event);
        if let Some(mut held) = held {
            let _ = held.changed().await;
        }
    }

    /// For a point outside async code: what follows runs once the hold is gone.
    pub(crate) fn defer(
        &self,
        runtime: &Handle,
        event: ProbeEvent,
        run: impl FnOnce() + Send + 'static,
    ) {
        let held = self.held(event);
        self.emit(event);
        match held {
            Some(mut held) => {
                runtime.spawn(async move {
                    let _ = held.changed().await;
                    run();
                });
            }
            None => run(),
        }
    }
}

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

#[derive(Debug, Clone, Copy, Default)]
struct Flags {
    /// The core's end of the executor's output is closed.
    cut: bool,
    /// Nothing is passed on to the core, not even the end.
    frozen: bool,
    cut_on_result: bool,
    fail_writes: bool,
    stall_writes: bool,
}

/// One launcher exec behind a [`TransportSwitch`].
pub struct Link {
    flags: watch::Sender<Flags>,
    /// What the core wrote.
    input: Mutex<Vec<u8>>,
    control: tokio::sync::Mutex<Option<Box<dyn ExecControl>>>,
    /// The executor's input, kept open after the core dropped its end.
    kept: Mutex<Option<Stdin>>,
    /// Dropping or killing the core's control no longer reaches the exec.
    detached: AtomicBool,
    results: watch::Sender<usize>,
    states: watch::Sender<usize>,
    stalled: watch::Sender<bool>,
    closed: watch::Sender<bool>,
}

impl Link {
    fn detach(&self) {
        self.detached.store(true, Ordering::SeqCst);
    }

    /// The core sees the end of the stream; the executor goes on.
    pub fn cut(&self) {
        self.detach();
        self.flags.send_modify(|flags| flags.cut = true);
    }

    /// Ends the executor, waits for its exit and only then lets the core see the end.
    pub async fn cut_and_kill(&self) {
        self.detach();
        self.flags.send_modify(|flags| flags.frozen = true);
        if let Some(mut control) = self.control.lock().await.take() {
            control.kill().expect("kill the executor");
            control.wait().await.expect("the executor's exit");
        }
        self.flags.send_modify(|flags| flags.cut = true);
    }

    /// Cuts in place of passing on the next result frame.
    pub fn cut_on_result(&self) {
        self.detach();
        self.flags.send_modify(|flags| flags.cut_on_result = true);
    }

    /// Every later write of the core fails; the executor goes on.
    pub fn fail_writes(&self) {
        self.detach();
        self.flags.send_modify(|flags| flags.fail_writes = true);
    }

    /// Every later write of the core stays pending.
    pub fn stall_writes(&self) {
        self.flags.send_modify(|flags| flags.stall_writes = true);
    }

    /// Waits until a write is stalled.
    pub async fn stalled(&self) {
        let _ = self.stalled.subscribe().wait_for(|stalled| *stalled).await;
    }

    /// Waits until the executor wrote `count` result frames.
    pub async fn results(&self, count: usize) {
        let _ = self
            .results
            .subscribe()
            .wait_for(|results| *results >= count)
            .await;
    }

    /// Waits until `count` answers to queries are on their way to the core.
    pub async fn states(&self, count: usize) {
        let _ = self
            .states
            .subscribe()
            .wait_for(|states| *states >= count)
            .await;
    }

    /// Waits until the core dropped its end of the exec's input.
    pub async fn closed(&self) {
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }

    /// The frames the core wrote.
    #[must_use]
    pub fn input(&self) -> Vec<CoreFrame> {
        lock(&self.input)
            .split_inclusive(|byte| *byte == b'\n')
            .filter_map(|line| line.strip_suffix(b"\n"))
            .map(|line| decode(line).expect("a core frame"))
            .collect()
    }
}

struct TappedStdin {
    inner: Option<Stdin>,
    link: Arc<Link>,
}

impl TappedStdin {
    fn inner(&mut self) -> Pin<&mut Stdin> {
        Pin::new(self.inner.as_mut().expect("kept only on drop"))
    }
}

impl AsyncWrite for TappedStdin {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let flags = *self.link.flags.borrow();
        if flags.fail_writes {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if flags.stall_writes {
            // Never woken: only the writer's own limit or an abort ends this.
            self.link.stalled.send_replace(true);
            return Poll::Pending;
        }
        let written = self.inner().poll_write(context, data);
        if let Poll::Ready(Ok(count)) = &written {
            lock(&self.link.input).extend_from_slice(&data[..*count]);
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner().poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner().poll_shutdown(context)
    }
}

impl Drop for TappedStdin {
    fn drop(&mut self) {
        if self.link.detached.load(Ordering::SeqCst) {
            *lock(&self.link.kept) = self.inner.take();
        }
        self.link.closed.send_replace(true);
    }
}

struct SharedControl(Arc<Link>);

#[async_trait]
impl ExecControl for SharedControl {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        match self.0.control.lock().await.as_mut() {
            Some(control) => control.wait().await,
            None => Ok(ExecOutcome::Killed),
        }
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        if self.0.detached.load(Ordering::SeqCst) {
            return Ok(());
        }
        match self.0.control.try_lock() {
            Ok(mut control) => control.as_mut().map_or(Ok(()), |control| control.kill()),
            Err(_) => Ok(()),
        }
    }
}

impl Drop for SharedControl {
    fn drop(&mut self) {
        if !self.0.detached.load(Ordering::SeqCst)
            && let Ok(mut control) = self.0.control.try_lock()
        {
            drop(control.take());
        }
    }
}

/// Passes the executor's output on, line by line, as the flags allow. The real stream stays
/// open until the executor closes it, so a cut is invisible to the executor.
async fn pump(mut from: Box<dyn AsyncRead + Send + Unpin>, to: DuplexStream, link: Arc<Link>) {
    let mut changes = link.flags.subscribe();
    let mut to = Some(to);
    let mut chunk = vec![0; 8192];
    let mut line = Vec::new();
    let mut ended = false;
    loop {
        let flags = *changes.borrow_and_update();
        if flags.cut || (ended && !flags.frozen) {
            to = None;
        }
        if ended && to.is_none() {
            return;
        }
        tokio::select! {
            read = from.read(&mut chunk), if !ended => match read {
                Ok(0) | Err(_) => ended = true,
                Ok(count) => {
                    for &byte in &chunk[..count] {
                        line.push(byte);
                        if byte != b'\n' {
                            continue;
                        }
                        let result = line.starts_with(br#"{"t":"result""#);
                        if result && link.flags.borrow().cut_on_result {
                            link.flags.send_modify(|flags| flags.cut = true);
                        }
                        let flags = *link.flags.borrow();
                        if flags.cut {
                            to = None;
                        } else if !flags.frozen && let Some(to) = &mut to {
                            // The core may be gone already.
                            let _ = to.write_all(&line).await;
                        }
                        if result {
                            link.results.send_modify(|results| *results += 1);
                        }
                        if line.starts_with(br#"{"t":"state""#) {
                            link.states.send_modify(|states| *states += 1);
                        }
                        line.clear();
                    }
                }
            },
            _ = changes.changed() => {}
        }
    }
}

struct ExecRule {
    pattern: Vec<String>,
    arrived: watch::Sender<usize>,
    abandoned: watch::Sender<usize>,
    release: watch::Receiver<()>,
}

/// Counts a held exec that its caller gave up.
struct Abandoned(Option<watch::Sender<usize>>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        if let Some(abandoned) = &self.0 {
            abandoned.send_modify(|abandoned| *abandoned += 1);
        }
    }
}

/// Matching execs wait while this lives.
#[must_use]
pub struct ExecHold {
    arrived: watch::Receiver<usize>,
    abandoned: watch::Receiver<usize>,
    _release: watch::Sender<()>,
}

impl ExecHold {
    /// Waits until `count` execs arrived here.
    pub async fn arrived(&mut self, count: usize) {
        let _ = self.arrived.wait_for(|arrived| *arrived >= count).await;
    }

    /// Waits until `count` held execs were given up by their callers.
    pub async fn abandoned(&mut self, count: usize) {
        let _ = self
            .abandoned
            .wait_for(|abandoned| *abandoned >= count)
            .await;
    }
}

/// Wraps the streams of every launcher exec so that a test can record and break them;
/// every other exec passes through unless it is held.
pub struct TransportSwitch {
    inner: Arc<dyn CloudProvider>,
    links: watch::Sender<Vec<Arc<Link>>>,
    launches: watch::Sender<usize>,
    rules: Mutex<Vec<ExecRule>>,
}

fn matches(spec: &ExecSpec, pattern: &[String]) -> bool {
    pattern
        .iter()
        .all(|part| spec.argv().iter().any(|arg| arg.contains(part)))
}

impl TransportSwitch {
    #[must_use]
    pub fn new(inner: Arc<dyn CloudProvider>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            links: watch::channel(Vec::new()).0,
            launches: watch::channel(0).0,
            rules: Mutex::default(),
        })
    }

    /// The launcher execs asked for, held ones included.
    #[must_use]
    pub fn launches(&self) -> usize {
        *self.launches.borrow()
    }

    /// The launcher exec number `index` (from 0), once it is established.
    pub async fn link(&self, index: usize) -> Arc<Link> {
        let mut links = self.links.subscribe();
        let links = links
            .wait_for(|links| links.len() > index)
            .await
            .expect("the switch is alive");
        Arc::clone(&links[index])
    }

    /// Holds every exec whose arguments contain all of `pattern`, before it starts.
    pub fn hold_exec(&self, pattern: &[&str]) -> ExecHold {
        let (arrived, arrivals) = watch::channel(0);
        let (abandoned, abandonments) = watch::channel(0);
        let (release, held) = watch::channel(());
        lock(&self.rules).push(ExecRule {
            pattern: pattern.iter().map(|part| (*part).to_owned()).collect(),
            arrived,
            abandoned,
            release: held,
        });
        ExecHold {
            arrived: arrivals,
            abandoned: abandonments,
            _release: release,
        }
    }

    fn held(&self, spec: &ExecSpec) -> Option<(watch::Receiver<()>, Abandoned)> {
        let mut rules = lock(&self.rules);
        rules.retain(|rule| rule.release.has_changed().is_ok());
        let rule = rules.iter().find(|rule| matches(spec, &rule.pattern))?;
        rule.arrived.send_modify(|arrived| *arrived += 1);
        Some((
            rule.release.clone(),
            Abandoned(Some(rule.abandoned.clone())),
        ))
    }
}

#[async_trait]
impl CloudProvider for TransportSwitch {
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
        let launcher = matches(spec, &["evorch-launch".to_owned()]);
        if launcher {
            self.launches.send_modify(|launches| *launches += 1);
        }
        if let Some((mut held, mut abandoned)) = self.held(spec) {
            let _ = held.changed().await;
            abandoned.0 = None;
        }
        let stream = self.inner.exec(env, spec).await?;
        if !launcher {
            return Ok(stream);
        }
        let ExecStream {
            stdin,
            stdout,
            control,
        } = stream;
        let link = Arc::new(Link {
            flags: watch::channel(Flags::default()).0,
            input: Mutex::default(),
            control: tokio::sync::Mutex::new(Some(control)),
            kept: Mutex::default(),
            detached: AtomicBool::new(false),
            results: watch::channel(0).0,
            states: watch::channel(0).0,
            stalled: watch::channel(false).0,
            closed: watch::channel(false).0,
        });
        let (to, from) = tokio::io::duplex(64 * 1024);
        tokio::spawn(pump(stdout, to, Arc::clone(&link)));
        self.links
            .send_modify(|links| links.push(Arc::clone(&link)));
        Ok(ExecStream {
            stdin: Box::new(TappedStdin {
                inner: Some(stdin),
                link: Arc::clone(&link),
            }),
            stdout: Box::new(from),
            control: Box::new(SharedControl(link)),
        })
    }
}
