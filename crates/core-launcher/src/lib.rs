//! Local cold-start coordination. This is deliberately separate from the wire
//! client: GUI/CLI integration belongs to later PRs. The shared crash budget
//! (`budget`) gates every cold start. On Windows the core is started with
//! `LaunchGuard::spawn_core`, the one process start of the client side (#1954).
pub mod budget;
/// On aarch64-darwin the probe, the targets and the connect-only diagnostics (ADR 0054 step 4);
/// the exec itself and the self-description entry arrive with step 5.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod handoff;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod handoff_description;
#[cfg(unix)]
pub mod successor;
#[cfg(unix)]
pub mod update_paths;

pub use budget::{BudgetError, CRASH_BUDGET_LIMIT, CRASH_BUDGET_WINDOW, CrashBudget};

use core_instance::{ConfigIdentity, InstanceError, LaunchGuard, validate_socket};
#[cfg(windows)]
use core_instance::{CoreChild, CoreExecutable};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(unix)]
use std::{
    os::unix::fs::MetadataExt,
    process::{Child, Command, Stdio},
};
use tokio::{sync::mpsc, time::Instant};
#[cfg(unix)]
use workbench_client::UnixTransport;
use workbench_client::{ClientConfig, ClientError, TransportError, WorkbenchClient};
use workbench_protocol::{
    handshake::{CoreState, RecommendedAction, RejectReason, StartupStep},
    ids::CoreIdentity,
};

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Instance(#[from] InstanceError),
    /// Budget exhausted or ledger untrusted: needs a person, never retry.
    #[error(transparent)]
    Budget(#[from] BudgetError),
    /// The running core speaks another version, identity or capability set.
    /// It is left running: only a person may restart it at a safe point.
    #[error(
        "the running core cannot be used by this client ({detail}); the running core was NOT stopped. {advice}"
    )]
    Incompatible {
        detail: String,
        advice: &'static str,
    },
    #[error("core readiness/handshake rejected: {0}")]
    Readiness(String),
    #[error("core exited before ready: {0}")]
    Exited(std::process::ExitStatus),
    #[error("core not ready before diagnostic deadline; no lock was stolen and no core was killed")]
    NotReady,
    /// A core accepted the connection and said nothing until the deadline: a core
    /// before protocol-level startup progress does so while it still starts.
    #[error(
        "the core accepted the connection but did not answer before the diagnostic deadline; it may be an older core that is still starting. Reconnecting after it has finished starting will report an explicit version mismatch. No lock was stolen and no core was killed."
    )]
    Unanswered,
}

impl LaunchError {
    /// The crash budget refused the start. Retrying cannot help until the
    /// reason (shown by Display) is dealt with.
    pub fn is_budget_blocked(&self) -> bool {
        matches!(self, Self::Budget(_))
    }
    /// A running core with a version, identity or capability mismatch. Retrying
    /// cannot help, and nothing stops that core.
    pub fn is_incompatible(&self) -> bool {
        matches!(self, Self::Incompatible { .. })
    }
    /// A core took the connection and never answered the handshake.
    pub fn is_unanswered(&self) -> bool {
        matches!(self, Self::Unanswered)
    }
}

/// An endpoint record that cannot be read, told apart from a failing pipe
/// connection, which can carry the same OS code. The `io::Error` keeps the kind;
/// `Display`, `Debug` and `source()` keep the original error.
#[cfg(windows)]
#[derive(thiserror::Error)]
#[error("endpoint record: {0}")]
struct EndpointRecordError(#[source] io::Error);
#[cfg(windows)]
impl EndpointRecordError {
    fn wrap(error: io::Error) -> io::Error {
        io::Error::new(error.kind(), Self(error))
    }
}
#[cfg(windows)]
impl std::fmt::Debug for EndpointRecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "endpoint record: {:?}", self.0)
    }
}

/// A sibling distribution binary or explicitly configured absolute executable.
/// No PATH or current-working-directory lookup.
#[derive(Debug, Clone)]
pub struct CoreBinary(PathBuf);
/// Windows checks who can change the file and its directories, and checks and pins them
/// again just before every start (see [`CoreExecutable`]).
#[cfg(windows)]
impl CoreBinary {
    pub fn sibling() -> io::Result<Self> {
        let current = std::env::current_exe()?;
        Self::explicit(&current.with_file_name("evorch-core.exe"))
    }
    pub fn explicit(path: &Path) -> io::Result<Self> {
        Ok(Self(CoreExecutable::open(path)?.path().to_owned()))
    }
}
#[cfg(unix)]
impl CoreBinary {
    pub fn sibling() -> io::Result<Self> {
        let current = std::env::current_exe()?;
        Self::explicit(&current.with_file_name("evorch-core"))
    }
    pub fn explicit(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() || fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "core binary must be an absolute regular executable",
            ));
        }
        let path = fs::canonicalize(path)?;
        let m = fs::metadata(&path)?;
        let uid = rustix::process::geteuid().as_raw();
        if !m.is_file()
            || m.mode() & 0o111 == 0
            || m.mode() & 0o6022 != 0
            || (m.uid() != uid && m.uid() != 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe core executable",
            ));
        }
        for parent in path.ancestors().skip(1) {
            let m = fs::metadata(parent)?;
            // Root-owned sticky /tmp is safe; a writable distribution directory is not.
            if (m.uid() != uid && m.uid() != 0)
                || (m.mode() & 0o022 != 0 && !(m.uid() == 0 && m.mode() & 0o1000 != 0))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe core executable directory",
                ));
            }
        }
        Ok(Self(path))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchStage {
    WaitingForLaunch,
    BeforeSpawn,
    Spawned(u32),
    LifetimeBusy,
    AlreadyRunning,
    /// A core holds the handshake while it starts, and says where it is.
    CoreStarting(StartupStep),
}

/// A control connection and the exact endpoint selected by discovery.
/// Keep the endpoint in the connection actor; never give it to a feature.
pub struct ConnectedCore {
    pub client: WorkbenchClient,
    pub endpoint: PathBuf,
    /// The process id the kernel reports for the core's end of the connection
    /// (`SO_PEERCRED`), when it reports one.
    pub peer_pid: Option<u32>,
}

/// What [`Launcher::probe_existing`] found.
pub enum Probe {
    /// A core of this configuration answered, and the endpoint record agrees with it.
    Connected(ConnectedCore),
    /// Nothing listens, or the owner went away during the handshake.
    NoCore,
    /// A core of this configuration answered Ready, but the epoch in its endpoint record
    /// is not the one in its hello. The core rewrites the record a moment after the
    /// projection invalidates, so this is a live core that is not attachable yet, not a
    /// missing one. Nothing was attached.
    EpochMismatch { recorded: u64, hello: u64 },
}

pub struct Launcher {
    config: ConfigIdentity,
    binary: CoreBinary,
    standard_socket: PathBuf,
    client: ClientConfig,
    diagnostic_after: Duration,
}
impl Launcher {
    pub fn new(
        config: ConfigIdentity,
        binary: CoreBinary,
        client: ClientConfig,
    ) -> io::Result<Self> {
        let socket = config.default_socket()?;
        Self::with_socket(config, binary, client, socket)
    }
    /// Explicit socket selection avoids mutating process environment in embedders.
    pub fn with_socket(
        config: ConfigIdentity,
        binary: CoreBinary,
        mut client: ClientConfig,
        standard_socket: PathBuf,
    ) -> io::Result<Self> {
        core_instance::validate_endpoint_path(&standard_socket)?;
        client.desired_core = Some(CoreIdentity::new(config.identity()).map_err(io::Error::other)?);
        Ok(Self {
            config,
            binary,
            standard_socket,
            client,
            diagnostic_after: Duration::from_secs(30),
        })
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    /// Where this launcher connects, for a connect-only wait (a planned restart):
    /// the same configuration and socket, and nothing that can start a core.
    pub fn connect_target(&self) -> handoff::diagnostics::connect::ConnectTarget {
        handoff::diagnostics::connect::ConnectTarget::with_socket(
            self.config.clone(),
            self.standard_socket.clone(),
        )
    }
    /// The client configuration every connection of this launcher uses.
    pub fn client_config(&self) -> &ClientConfig {
        &self.client
    }
    pub fn config(&self) -> &ConfigIdentity {
        &self.config
    }
    /// The core this launcher starts when asked to start one.
    pub fn binary(&self) -> &CoreBinary {
        &self.binary
    }
    /// A production diagnostic deadline, not a reason to force an owner out.
    pub fn diagnostic_after(mut self, duration: Duration) -> Self {
        self.diagnostic_after = duration;
        self
    }
    pub async fn connect_or_start(&self) -> Result<WorkbenchClient, LaunchError> {
        self.connect_or_start_observed(|_| ()).await
    }
    /// Instrumentation points also allow process tests to stop at exact phases.
    pub async fn connect_or_start_observed(
        &self,
        observe: impl Fn(LaunchStage),
    ) -> Result<WorkbenchClient, LaunchError> {
        self.connect_or_start_with_endpoint_observed(observe)
            .await
            .map(|connected| connected.client)
    }
    /// Connect to a core that is already running; never start one. `Ok(None)`
    /// means none answered (nothing listens, or it went away during the
    /// handshake). Takes no launch guard and touches no crash budget, so it can
    /// tell a lost connection to a live core from a dead core without risking a
    /// start.
    pub async fn connect_existing(
        &self,
        within: Duration,
    ) -> Result<Option<ConnectedCore>, LaunchError> {
        Ok(match self.probe_existing(within).await? {
            Probe::Connected(connected) => Some(connected),
            Probe::NoCore | Probe::EpochMismatch { .. } => None,
        })
    }
    /// [`Self::connect_existing`] that tells a core whose endpoint record has not caught
    /// up (see [`Probe::EpochMismatch`]) from no core at all. Never starts a core, takes
    /// no launch guard and touches no crash budget.
    pub async fn probe_existing(&self, within: Duration) -> Result<Probe, LaunchError> {
        tokio::time::timeout(within, self.probe(&|_| (), None))
            .await
            .map_err(|_| LaunchError::NotReady)?
    }
    /// [`Self::connect_existing`] that reports a starting core to `observe` and
    /// then waits for it: `within` bounds the answer, not the start it announced.
    pub async fn connect_existing_observed(
        &self,
        within: Duration,
        observe: impl Fn(LaunchStage),
    ) -> Result<Option<ConnectedCore>, LaunchError> {
        let (events, attempts) = mpsc::unbounded_channel();
        let probe = self.probe(&observe, Some(&events));
        Ok(
            match hold_aware(probe, attempts, within, || LaunchError::NotReady).await? {
                Probe::Connected(connected) => Some(connected),
                Probe::NoCore | Probe::EpochMismatch { .. } => None,
            },
        )
    }
    /// Connect once, retaining the selected endpoint for subordinate data readers.
    pub async fn connect_or_start_with_endpoint(&self) -> Result<ConnectedCore, LaunchError> {
        self.connect_or_start_with_endpoint_observed(|_| ()).await
    }
    /// [`Self::connect_or_start_with_endpoint`] that reports each stage, for a
    /// client that shows the launch. The same stage is reported on every poll.
    ///
    /// The diagnostic deadline does not run while a starting core holds the
    /// handshake; it starts again when that connection ends.
    pub async fn connect_or_start_with_endpoint_observed(
        &self,
        observe: impl Fn(LaunchStage),
    ) -> Result<ConnectedCore, LaunchError> {
        let (events, attempts) = mpsc::unbounded_channel();
        let run = self.run(&observe, &events);
        hold_aware(run, attempts, self.diagnostic_after, || {
            LaunchError::Unanswered
        })
        .await
    }
    async fn connect(
        &self,
        observe: &impl Fn(LaunchStage),
        events: &Events,
    ) -> Result<Option<ConnectedCore>, LaunchError> {
        Ok(match self.probe(observe, Some(events)).await? {
            Probe::Connected(connected) => Some(connected),
            Probe::NoCore | Probe::EpochMismatch { .. } => None,
        })
    }
    /// The sockets a core of this configuration may listen on, with the epoch
    /// its endpoint record claims for the first.
    fn candidates(&self) -> Result<Vec<(PathBuf, Option<u64>)>, LaunchError> {
        let mut candidates = Vec::new();
        let record = self.config.read_record();
        #[cfg(windows)]
        let record = record.map_err(EndpointRecordError::wrap);
        if let Some(record) = record? {
            candidates.push((record.socket, Some(record.epoch)));
        }
        if !candidates.iter().any(|(p, _)| p == &self.standard_socket) {
            candidates.push((self.standard_socket.clone(), None));
        }
        Ok(candidates)
    }
    async fn probe(
        &self,
        observe: &impl Fn(LaunchStage),
        events: Option<&Events>,
    ) -> Result<Probe, LaunchError> {
        let candidates = self.candidates()?;
        for (socket, epoch) in candidates {
            match validate_socket(&socket) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
            #[cfg(unix)]
            let transport = match UnixTransport::connect(&socket).await {
                Ok(t) => t,
                Err(TransportError::Disconnected) => continue,
                Err(e) => return Err(LaunchError::Readiness(e.to_string())),
            };
            #[cfg(unix)]
            let peer_pid = transport.peer_pid();
            #[cfg(windows)]
            let (transport, peer_pid) = match core_instance::connect_pipe(&socket) {
                Ok((pipe, pid)) => {
                    let (read, write) = tokio::io::split(pipe);
                    (
                        workbench_client::StreamTransport::new(read, write),
                        Some(pid),
                    )
                }
                // 231 is ERROR_PIPE_BUSY.
                Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(231) => {
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let attempt = events.map(SentHello::new);
            let on_starting = |step| {
                if let Some(attempt) = &attempt {
                    attempt.starting();
                }
                observe(LaunchStage::CoreStarting(step));
            };
            let answer =
                WorkbenchClient::connect_observed(transport, self.client.clone(), on_starting)
                    .await;
            let client = match answer {
                Ok(client) => client,
                // The owner can exit after accept, before replying to hello.
                // Reenter launch arbitration and reread discovery under it.
                Err(ClientError::Transport(TransportError::Disconnected)) => {
                    return Ok(Probe::NoCore);
                }
                Err(ClientError::HandshakeRejected(r))
                    if matches!(
                        r.reason,
                        RejectReason::UnsupportedVersion
                            | RejectReason::MissingCapabilities
                            | RejectReason::CoreMismatch
                    ) =>
                {
                    return Err(LaunchError::Incompatible {
                        detail: format!("{:?}: {}", r.reason, r.message),
                        advice: match r.recommended_action {
                            RecommendedAction::UpgradeClient => {
                                "Update this client to the core's version."
                            }
                            RecommendedAction::UpgradeCore | RecommendedAction::RestartCore => {
                                "Finish the running work, then restart the core at a safe point (or update it)."
                            }
                            _ => "Use a client of the same build as the core.",
                        },
                    });
                }
                Err(e @ ClientError::UnsupportedCapability(_)) => {
                    return Err(LaunchError::Incompatible {
                        detail: e.to_string(),
                        advice: "Use a client of the same build as the core.",
                    });
                }
                Err(e) => return Err(LaunchError::Readiness(e.to_string())),
            };
            // Version, identity and required capabilities are checked by the wire
            // client. A saved epoch must also agree with the live hello.
            let hello = client.server_hello();
            if hello.instance_epoch.0 == 0 || hello.status.state != CoreState::Ready {
                return Err(LaunchError::Readiness(
                    "epoch or core state mismatch".into(),
                ));
            }
            if let Some(recorded) = epoch.filter(|e| *e != hello.instance_epoch.0) {
                // The record may predate this connection. Never attach using a
                // mismatched hint; reread it after acquiring launch instead.
                return Ok(Probe::EpochMismatch {
                    recorded,
                    hello: hello.instance_epoch.0,
                });
            }
            return Ok(Probe::Connected(ConnectedCore {
                client,
                endpoint: socket,
                peer_pid,
            }));
        }
        Ok(Probe::NoCore)
    }
    /// Sockets left by a core that died without dropping its `Instance`.
    /// Only meaningful while the launch guard is held and the lifetime lock is
    /// free: then no live owner can exist.
    #[cfg(unix)]
    fn stale_sockets(&self) -> Result<Vec<PathBuf>, LaunchError> {
        let mut candidates = vec![self.standard_socket.clone()];
        if let Some(record) = self.config.read_record()?
            && record.socket != self.standard_socket
        {
            candidates.push(record.socket);
        }
        let mut stale = Vec::new();
        for socket in candidates {
            match fs::symlink_metadata(&socket) {
                Ok(_) => {
                    validate_socket(&socket)?;
                    stale.push(socket);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(stale)
    }
    /// Everything before a spawn under `launch`, which the caller holds with
    /// the lifetime lock seen free: revalidate `binary`, count a crash the
    /// stale sockets prove (unless `count_stale_as_crash` is false, for a caller that
    /// knows the core behind them was stopped cleanly), admit the start against the
    /// crash budget and remove the stale sockets.
    #[cfg(unix)]
    fn prepare_spawn(
        &self,
        launch: &LaunchGuard,
        binary: &CoreBinary,
        count_stale_as_crash: bool,
    ) -> Result<CoreBinary, LaunchError> {
        let binary = CoreBinary::explicit(&binary.0)?;
        // The crash is recorded before its evidence is removed, so a
        // death in between can only over-count, never hide a crash.
        let stale = self.stale_sockets()?;
        let admitted = CrashBudget::admit_start(launch, count_stale_as_crash && !stale.is_empty());
        if !matches!(admitted, Err(BudgetError::Ledger { .. })) {
            remove_sockets(&stale)?;
        }
        admitted?;
        Ok(binary)
    }
    /// An endpoint record left while the lifetime lock is free is what a core that died
    /// without dropping its `Instance` leaves (a clean exit removes it).
    #[cfg(windows)]
    fn stale_record(&self) -> Result<bool, LaunchError> {
        Ok(self.config.read_record()?.is_some())
    }
    #[cfg(windows)]
    fn remove_record(&self) -> Result<(), LaunchError> {
        match fs::remove_file(self.config.record_path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
    /// The Windows form of the Unix function above; the returned executable stays pinned
    /// until the caller has started it.
    #[cfg(windows)]
    fn prepare_spawn(
        &self,
        launch: &LaunchGuard,
        binary: &CoreBinary,
        count_stale_as_crash: bool,
    ) -> Result<CoreExecutable, LaunchError> {
        let core = CoreExecutable::open(&binary.0)?;
        // Recorded before its evidence is removed, as on Unix.
        let stale = self.stale_record()?;
        let admitted = CrashBudget::admit_start(launch, count_stale_as_crash && stale);
        if stale && !matches!(admitted, Err(BudgetError::Ledger { .. })) {
            self.remove_record()?;
        }
        admitted?;
        Ok(core)
    }
    #[cfg(unix)]
    fn start(&self, launch: &LaunchGuard) -> Result<Spawned, LaunchError> {
        // Revalidate immediately before spawn, including directory permissions.
        let binary = self.prepare_spawn(launch, &self.binary, true)?;
        Ok(Reap(Some(launch.spawn(self.core_command(&binary))?)))
    }
    #[cfg(windows)]
    fn start(&self, launch: &LaunchGuard) -> Result<Spawned, LaunchError> {
        let core = self.prepare_spawn(launch, &self.binary, true)?;
        Ok(launch.spawn_core(&core)?)
    }
    #[cfg(unix)]
    fn core_command(&self, binary: &CoreBinary) -> Command {
        let mut command = Command::new(&binary.0);
        command
            .arg("--config-dir")
            .arg(self.config.config_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        command
    }
    /// A core this launcher spawned exited before it was seen ready.
    fn record_crash(&self, launch: &LaunchGuard) -> Result<(), LaunchError> {
        // Persist the crash first. If that fails, say so (a record that
        // cannot be written must not read as "no crash"), and keep the
        // socket evidence for the next decision.
        CrashBudget::record_failed_start(launch)?;
        #[cfg(unix)]
        remove_sockets(&self.stale_sockets()?)?;
        #[cfg(windows)]
        self.remove_record()?;
        Ok(())
    }
    async fn run(
        &self,
        observe: &impl Fn(LaunchStage),
        events: &Events,
    ) -> Result<ConnectedCore, LaunchError> {
        if let Some(client) = self.connect(observe, events).await? {
            return Ok(client);
        }
        // Lock and filesystem changes have no portable async notification source.
        // Polling is production coordination; tests synchronize via observe/IPC.
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let launch = loop {
            match LaunchGuard::acquire(&self.config) {
                Ok(l) => break l,
                Err(InstanceError::AlreadyRunning) => observe(LaunchStage::WaitingForLaunch),
                Err(e) => return Err(e.into()),
            }
            if let Some(client) = self.connect(observe, events).await? {
                return Ok(client);
            }
            tick.tick().await;
        };
        let mut child: Option<Spawned> = None;
        let mut attempted_spawn = false;
        loop {
            if let Some(client) = self.connect(observe, events).await? {
                drop(launch); // close only; child independently holds the same OFD
                return Ok(client);
            }
            if !attempted_spawn {
                if launch.lifetime_available()? {
                    observe(LaunchStage::BeforeSpawn);
                    let spawned = self.start(&launch)?;
                    observe(LaunchStage::Spawned(spawned.id()));
                    child = Some(spawned);
                    attempted_spawn = true;
                } else {
                    // A disconnected owner may release lifetime later. Probe
                    // again under this same launch guard, never while unlocked.
                    observe(LaunchStage::LifetimeBusy);
                }
            }
            if let Some(c) = child.as_mut()
                && let Some(status) = c.try_wait()?
            {
                if status.code() != Some(2) {
                    self.record_crash(&launch)?;
                    return Err(LaunchError::Exited(status));
                }
                // Another owner won (not a crash, not counted): reconnect, never
                // blindly respawn.
                child = None;
                observe(LaunchStage::AlreadyRunning);
            }
            tick.tick().await;
        }
    }
}
/// What happens to one handshake, in order.
#[derive(Debug, Clone, Copy)]
enum AttemptEvent {
    HelloSent,
    Starting,
    Ended { at: Instant },
}
type Events = mpsc::UnboundedSender<AttemptEvent>;

/// Reports one handshake attempt, and its end however it ends.
struct SentHello<'a>(&'a Events);
impl<'a> SentHello<'a> {
    fn new(events: &'a Events) -> Self {
        // The receiver outlives the attempt; a closed one has no deadline left.
        let _ = events.send(AttemptEvent::HelloSent);
        Self(events)
    }
    fn starting(&self) {
        let _ = self.0.send(AttemptEvent::Starting);
    }
}
impl Drop for SentHello<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(AttemptEvent::Ended { at: Instant::now() });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Idle,
    AwaitingReply,
    /// A starting core holds the handshake: the deadline does not run.
    Holding,
}

/// The diagnostic deadline of a connect, against the attempts it makes.
#[derive(Debug)]
struct Deadline {
    attempt: Attempt,
    after: Duration,
}
impl Deadline {
    fn new(after: Duration) -> Self {
        Self {
            attempt: Attempt::Idle,
            after,
        }
    }
    /// The new expiry, when the event moves it. A connection that a starting
    /// core held and then lost gets the whole time again.
    fn apply(&mut self, event: AttemptEvent) -> Option<Instant> {
        let held = self.attempt == Attempt::Holding;
        self.attempt = match event {
            AttemptEvent::HelloSent => Attempt::AwaitingReply,
            AttemptEvent::Starting => Attempt::Holding,
            AttemptEvent::Ended { .. } => Attempt::Idle,
        };
        match event {
            // `MAX` is no deadline: there is nothing to move.
            AttemptEvent::Ended { at } if held => at.checked_add(self.after),
            _ => None,
        }
    }
    fn runs(&self) -> bool {
        self.attempt != Attempt::Holding
    }
}

/// Drive `attempt` under a deadline of `after`, which does not run while a
/// starting core holds the handshake. `on_silent` is the failure when the
/// deadline finds a hello without any answer.
async fn hold_aware<T>(
    attempt: impl Future<Output = Result<T, LaunchError>>,
    mut events: mpsc::UnboundedReceiver<AttemptEvent>,
    after: Duration,
    on_silent: fn() -> LaunchError,
) -> Result<T, LaunchError> {
    let mut deadline = Deadline::new(after);
    let sleep = tokio::time::sleep(after);
    tokio::pin!(attempt, sleep);
    loop {
        tokio::select! {
            biased;
            outcome = &mut attempt => return outcome,
            Some(event) = events.recv() => {
                if let Some(expires_at) = deadline.apply(event) {
                    sleep.as_mut().reset(expires_at);
                }
            }
            () = &mut sleep, if deadline.runs() => {
                return Err(match deadline.attempt {
                    Attempt::AwaitingReply => on_silent(),
                    Attempt::Idle | Attempt::Holding => LaunchError::NotReady,
                });
            }
        }
    }
}

#[cfg(unix)]
fn remove_sockets(sockets: &[PathBuf]) -> Result<(), LaunchError> {
    for socket in sockets {
        match fs::remove_file(socket) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
/// The core this launcher started. On Windows dropping it only closes the process handle.
#[cfg(unix)]
type Spawned = Reap;
#[cfg(windows)]
type Spawned = CoreChild;

// Reap without tying the lifetime of a successfully launched core to its client.
#[cfg(unix)]
struct Reap(Option<Child>);
#[cfg(unix)]
impl Reap {
    fn id(&self) -> u32 {
        self.0.as_ref().expect("owned child").id()
    }
    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.0.as_mut().expect("owned child").try_wait()
    }
}
#[cfg(unix)]
impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTER: Duration = Duration::from_secs(30);

    // Every transition of the deadline against the events of the attempts.
    #[tokio::test(start_paused = true)]
    async fn only_a_held_handshake_stops_the_deadline_and_its_end_restarts_it() {
        let start = Instant::now();
        let ended = |secs| AttemptEvent::Ended {
            at: start + Duration::from_secs(secs),
        };
        let mut deadline = Deadline::new(AFTER);
        assert_eq!((deadline.attempt, deadline.runs()), (Attempt::Idle, true));
        // An attempt that ends without a startup step moves nothing.
        assert_eq!(deadline.apply(AttemptEvent::HelloSent), None);
        assert_eq!(
            (deadline.attempt, deadline.runs()),
            (Attempt::AwaitingReply, true)
        );
        assert_eq!(deadline.apply(ended(5)), None);
        assert_eq!(deadline.attempt, Attempt::Idle);
        assert_eq!(deadline.apply(AttemptEvent::HelloSent), None);
        for _ in 0..2 {
            assert_eq!(deadline.apply(AttemptEvent::Starting), None);
            assert_eq!(
                (deadline.attempt, deadline.runs()),
                (Attempt::Holding, false)
            );
        }
        assert_eq!(
            deadline.apply(ended(400)),
            Some(start + Duration::from_secs(400) + AFTER)
        );
        assert_eq!((deadline.attempt, deadline.runs()), (Attempt::Idle, true));
        // No deadline stays no deadline.
        let mut unbounded = Deadline::new(Duration::MAX);
        unbounded.apply(AttemptEvent::Starting);
        assert_eq!(unbounded.apply(ended(1)), None);
    }
}
