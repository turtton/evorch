//! One resident SDK bridge per evorch run (ADR 0048, decisions 1 and 4).
//!
//! The core starts the bridge inside the product bwrap boundary, under the spawn
//! ledger and process guard, with a restricted egress relay as its only way out.
//! This type owns that process and the frame pipe. It never executes a tool: a
//! [`BridgeFrame::ToolCall`] leaves the SDK blocked until the host answers that
//! Claude tool-use ID with [`BridgeSession::reply_tool`] (a denial is the same
//! call with `is_error`).

use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use sandbox::{
    ChildKind, SpawnLedger,
    egress::{Connector, EgressPolicy, EgressRelay, global_only_connector},
    inference::{
        SANDBOX_AUTH_DIR, SANDBOX_CONFIG_DIR, SANDBOX_HOME, SANDBOX_RELAY_SOCKET, SANDBOX_TMP,
        SANDBOX_WORK,
    },
    owned::{OwnedChild, OwnedGroup},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout},
};

mod probes;
mod tree;

pub use probes::{BoundaryProbes, ProbeFinding};
pub use tree::{
    DarwinProc, HostProc, LinuxProc, ProcId, ProcSource, ProcStat, RetireError, Retired, TreeWatch,
};

use super::{
    auth::{AuthRefusal, Endpoints, LiveProfile, StoreIdentity},
    auth_store::{Generation, PreparedStore},
    bundle::{BridgeBundle, BundleError},
    efforts::EffortReport,
    protocol::{
        AccountProof, AccountReport, AuthStart, AuxiliaryStart, BridgeFrame, CatalogTool,
        CliLaunch, FrameReader, HostFrame, InputKind, Isolation, LoginFrame, McpServerStatus,
        PROTOCOL_VERSION, ProtocolError, StartFrame, ToolContent, encode, encode_stream,
        input_frames, tool_result_frames,
    },
    resident::ResidentPermit,
    stop,
};

/// The Claude Code default (`Im=1e8` in the pinned CLI), written out so that no
/// ambient setting can change it.
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 100_000_000;
const STDERR_TAIL_BYTES: usize = 8 * 1024;
/// The run area of the launch that checks a changed credential, below the session's own.
const REVERIFY_AREA: &str = "v";

/// The directory of a launch's relay socket below its run area. The check of a changed
/// credential has an area of its own below the session's (`v`), and its socket directory is
/// named so short that `v/r/e.sock` is shorter than the session's own `relay/e.sock`: wherever
/// the session's socket can be bound, the check's can be.
fn relay_dir_of(work_dir: &std::path::Path, check: bool) -> PathBuf {
    work_dir.join(if check { "r" } else { "relay" })
}

/// The Unix probe of a macOS launch below its run area (ADR 0053 D3). Named so short that the
/// check of a changed credential's `v/p/s` is shorter than the Linux session's `relay/e.sock`:
/// macOS allows 104 bytes where Linux allows 107, and wherever the Linux socket binds, both of
/// these do.
fn probe_socket_of(work_dir: &std::path::Path) -> PathBuf {
    work_dir.join("p").join("s")
}

fn reverify_area(work_dir: &std::path::Path) -> PathBuf {
    work_dir.join(REVERIFY_AREA)
}

const SANDBOX_CA_FILE: &str = "/ca/trusted.pem";

/// The directories and files of a launch as the child names them: bubblewrap's mount points on
/// Linux, the real paths on macOS, where nothing is remapped (ADR 0053 D3).
#[derive(Debug, Clone)]
struct ChildPaths {
    cwd: String,
    config_dir: String,
    home: String,
    tmp_dir: String,
    auth_dir: String,
    ca_file: String,
    /// macOS: the launch's own directories, emptied once the launch is confirmed stopped.
    #[cfg(target_os = "macos")]
    area: Option<super::child_area::ChildArea>,
}

impl ChildPaths {
    fn remapped() -> Self {
        Self {
            cwd: SANDBOX_WORK.to_owned(),
            config_dir: SANDBOX_CONFIG_DIR.to_owned(),
            home: SANDBOX_HOME.to_owned(),
            tmp_dir: SANDBOX_TMP.to_owned(),
            auth_dir: SANDBOX_AUTH_DIR.to_owned(),
            ca_file: SANDBOX_CA_FILE.to_owned(),
            #[cfg(target_os = "macos")]
            area: None,
        }
    }
}

/// The child's directories of a macOS launch ([`super::child_area`]): the working directory
/// every launch shares, and HOME and TMPDIR stable for every launch of one session and role and
/// made empty again each time; named by paths that carry no host identity.
#[cfg(target_os = "macos")]
fn child_area_of(config: &BridgeConfig) -> std::io::Result<super::child_area::ChildArea> {
    let role = if config.reverify {
        "check"
    } else if config.login {
        "login"
    } else {
        "session"
    };
    super::child_area::ChildArea::fresh(&super::child_area::key(
        &config.run_id,
        &config.session_id,
        role,
    ))
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error("the credential check refused the session: {0}")]
    Auth(#[from] AuthRefusal),
    #[error("inference sandbox refused to start: {0}")]
    Sandbox(#[from] sandbox::SandboxError),
    #[error("cannot start the bridge: {0}")]
    Spawn(std::io::Error),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("bridge did not become ready: {0}")]
    Startup(String),
    #[error(transparent)]
    Probe(#[from] ProbeFinding),
    #[error("the first attempt of the launch could not be confirmed gone")]
    FirstAttemptNotGone(#[source] RetireError),
    #[error("the effective MCP catalog is not the expected one: {0}")]
    CatalogMismatch(String),
    #[error("the upstream {0} is not a loopback address; only an offline loopback mock is allowed")]
    UpstreamNotLoopback(SocketAddr),
    #[error("the upstream CA file {0} is missing")]
    UpstreamCaMissing(PathBuf),
    #[error("bridge reported {code}: {message}")]
    Fatal { code: String, message: String },
    #[error("bridge pipe ended; stderr tail: {stderr_tail}")]
    Eof { stderr_tail: String },
    /// The launch's egress relay stopped accepting, so the child has no way out any more.
    #[error("{0}")]
    Relay(String),
    #[error("no pending MCP call {0}")]
    UnknownCall(String),
    #[error("timed out waiting for the bridge")]
    Timeout,
    #[error("the session was retired: its input is closed and nothing more is sent or answered")]
    Retired,
    /// Something of the check of a changed credential was left behind (its tree not confirmed
    /// gone, or its area not removed). `left` holds only fixed texts, the area's path and the OS
    /// error of a removal. Only `prove_again` makes it.
    #[error("{error}; {left}")]
    LeftBehind {
        error: Box<BridgeError>,
        left: String,
    },
    /// A launch of the check failed and its tree was not confirmed gone; consumed by
    /// `prove_again`.
    #[error("{error}; the check's process tree was not confirmed gone: {why}")]
    CheckNotRetired {
        error: Box<BridgeError>,
        why: NotRetired,
    },
}

/// Why the tree of a check of a changed credential is not confirmed gone, as a word of a closed
/// set: the retirement's own error can hold the lines of `/proc` (command names), which no log,
/// refusal or record of the run may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotRetired {
    Kill,
    Unobservable,
    StillRunning(usize),
    SpawnCleanup,
}

impl NotRetired {
    /// The kind of `error` and, for a tree that still ran, how many of its processes did. Nothing
    /// else of `error` is read.
    fn of(error: &RetireError) -> Self {
        match error {
            RetireError::Kill(_) => Self::Kill,
            RetireError::Unobservable(_) => Self::Unobservable,
            RetireError::StillRunning { running, .. } => Self::StillRunning(running.len()),
        }
    }
}

impl std::fmt::Display for NotRetired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kill => f.write_str("its process group could not be confirmed stopped"),
            Self::Unobservable => f.write_str("its process tree could not be observed"),
            Self::StillRunning(count) => {
                write!(f, "{count} of its processes still ran at the deadline")
            }
            Self::SpawnCleanup => f.write_str("the cleanup of its failed spawn was not confirmed"),
        }
    }
}

impl BridgeError {
    /// The kind of the failure as a word of a closed set, never its text.
    pub(super) const fn launch_failure(&self) -> super::hub::LaunchFailure {
        use super::hub::LaunchFailure as F;
        match self {
            Self::Bundle(_) => F::Bundle,
            Self::Auth(_) => F::CredentialCheck,
            Self::Sandbox(_) | Self::Relay(_) | Self::Probe(_) => F::Sandbox,
            Self::Spawn(_) => F::Spawn,
            Self::Protocol(_) => F::Protocol,
            Self::Startup(_) => F::Startup,
            Self::FirstAttemptNotGone(_) => F::FirstAttemptNotGone,
            Self::CatalogMismatch(_) => F::CatalogMismatch,
            Self::UpstreamNotLoopback(_) | Self::UpstreamCaMissing(_) => F::Upstream,
            Self::Fatal { .. } => F::BridgeFatal,
            Self::Eof { .. } | Self::UnknownCall(_) => F::BridgeEnded,
            Self::Timeout => F::BridgeTimeout,
            Self::Retired => F::Retired,
            Self::LeftBehind { .. } | Self::CheckNotRetired { .. } => F::CredentialCheck,
        }
    }
}

/// What a logical start did, counted where it happens and never inferred from its error: how
/// many attempts entered `launch` (only from there on can a process exist), how many of their
/// trees were confirmed gone, and the last of those trees. A launch with a launch record reads
/// it when the start fails (see [`stop::finish_failed`]).
#[derive(Debug, Default)]
pub(super) struct StartTrace {
    /// A refusal after `ready` retires the tree (a launch with a launch record).
    retire_refusals: bool,
    entered: u32,
    gone: u32,
    last: Option<(ProcId, Option<ProcId>, Vec<ProcId>)>,
}

impl StartTrace {
    /// The trace of a launch that keeps a launch record.
    pub(super) fn recorded() -> Self {
        Self {
            retire_refusals: true,
            ..Self::default()
        }
    }

    const fn enter(&mut self) {
        self.entered += 1;
    }

    /// Counts the attempt of `session` if its tree was confirmed gone.
    fn note_retired(&mut self, session: &BridgeSession) {
        if session.retired().is_some() {
            self.gone += 1;
            self.last = session.tree_taken();
        }
    }

    pub(super) fn end(&self) -> stop::StartEnd {
        match (self.entered, self.gone) {
            (0, _) => stop::StartEnd::NothingSpawned,
            (entered, gone) if entered == gone => stop::StartEnd::Gone(self.last.clone()),
            _ => stop::StartEnd::Unknown,
        }
    }
}

/// The one upstream the launcher may reach before authentication and the
/// provider terms are approved (ADR 0048, K9): a loopback TLS server standing in
/// for `api.anthropic.com`. There is no constructor for the real service.
#[derive(Debug, Clone)]
pub struct LoopbackUpstream {
    addr: SocketAddr,
    ca_file: PathBuf,
}

impl LoopbackUpstream {
    /// # Errors
    /// `addr` is not a loopback address, or `ca_file` (the PEM the Claude Code
    /// child must trust for the mock's certificate) does not exist.
    pub fn new(addr: SocketAddr, ca_file: PathBuf) -> Result<Self, BridgeError> {
        if !addr.ip().is_loopback() {
            return Err(BridgeError::UpstreamNotLoopback(addr));
        }
        if !ca_file.is_absolute() || !ca_file.is_file() {
            return Err(BridgeError::UpstreamCaMissing(ca_file));
        }
        Ok(Self { addr, ca_file })
    }

    fn connector(&self) -> Connector {
        let addr = self.addr;
        Arc::new(move |_, _| Box::pin(async move { tokio::net::TcpStream::connect(addr).await }))
    }
}

/// The two launch configurations, exclusive: the offline one (dummy credential, loopback
/// mock) and the live one (dedicated profile, official destinations). A value is one of them,
/// so no launch can carry both a dummy credential and a profile, or the mock CA and the
/// official hosts.
#[derive(Clone)]
pub enum AuthLaunch {
    Offline(LoopbackUpstream),
    Live(LiveProfile),
}

impl AuthLaunch {
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    /// The destinations the egress relay allows for this launch.
    pub fn egress_policy(&self) -> EgressPolicy {
        match self {
            Self::Offline(_) => EgressPolicy::anthropic_inference(),
            Self::Live(_) => EgressPolicy::anthropic_live(),
        }
    }

    fn connector(&self) -> Connector {
        match self {
            Self::Offline(upstream) => upstream.connector(),
            Self::Live(profile) => match &profile.endpoints {
                Endpoints::Official => global_only_connector(),
                #[cfg(feature = "live-test-endpoints")]
                Endpoints::Redirected(upstream) => upstream.connector(),
            },
        }
    }

    /// The CA file the child is told to trust in addition to the public roots: only the
    /// loopback mock has one. The official live launch has none.
    fn ca_file(&self) -> Option<&std::path::Path> {
        match self {
            Self::Offline(upstream) => Some(&upstream.ca_file),
            Self::Live(profile) => match &profile.endpoints {
                Endpoints::Official => None,
                #[cfg(feature = "live-test-endpoints")]
                Endpoints::Redirected(upstream) => Some(&upstream.ca_file),
            },
        }
    }

    fn auth_start(&self, store: Option<&StoreIdentity>, auth_dir: &str) -> AuthStart {
        match (self, store) {
            (Self::Live(_), Some(store)) => AuthStart::Profile {
                dir: auth_dir.to_owned(),
                dev: store.dev.to_string(),
                ino: store.ino.to_string(),
            },
            _ => AuthStart::OfflineDummy,
        }
    }

    /// The whole environment of the bridge process. No HOME or passwd entry exists in the
    /// namespace, and Node needs a home directory. Only the offline launch carries a
    /// credential (the dummy one); a live launch carries none: the child reads the profile's
    /// store itself, and no token ever travels in the environment, argv or a frame.
    pub fn child_env(&self) -> Vec<(String, String)> {
        self.child_env_at(&ChildPaths::remapped())
    }

    fn child_env_at(&self, paths: &ChildPaths) -> Vec<(String, String)> {
        let mut env = vec![
            ("HOME".to_owned(), paths.home.clone()),
            ("TMPDIR".to_owned(), paths.tmp_dir.clone()),
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
        ];
        if self.ca_file().is_some() {
            env.push(("NODE_EXTRA_CA_CERTS".to_owned(), paths.ca_file.clone()));
        }
        if !self.is_live() {
            env.push((
                "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
                "offline-dummy".to_owned(),
            ));
        }
        env
    }
}

#[derive(Clone)]
pub struct BridgeConfig {
    pub bundle: BridgeBundle,
    /// Host directory owned by this session: holds the SDK transcript
    /// (`config/`) and the relay socket (`relay/`).
    pub work_dir: PathBuf,
    pub model: String,
    pub system_prompt: String,
    pub catalog: Vec<CatalogTool>,
    pub mcp_timeout_ms: u64,
    /// Output cap and reasoning effort of the session; `None` leaves the SDK's own.
    pub max_output_tokens: Option<u64>,
    pub effort: Option<String>,
    /// The SDK session the run owns, and whether it continues the transcript copy that
    /// holds it (`true`) or starts under this ID (`false`).
    pub session_id: String,
    pub resume: bool,
    /// Whether a resumed session keeps the system prompt and tool catalog saved in its
    /// transcript (`true`) or takes the ones in this config (`false`; a resume only).
    pub system_snapshot: bool,
    /// Where the transcript copy lives. `None` keeps it inside `work_dir`; a run that
    /// can be resumed keeps it in its own persistent directory instead.
    pub config_dir: Option<PathBuf>,
    /// How the child authenticates and where it is allowed to go. Exactly one of the two
    /// launch configurations; there is no value that is both.
    pub launch: AuthLaunch,
    /// The core-owned ledger: the sandbox probe and the bridge are both registered in it.
    pub ledger: SpawnLedger,
    /// An explicit bubblewrap executable. `None` locates one the usual way; either
    /// way a bubblewrap that cannot unshare the namespaces refuses the launch.
    pub bwrap_program: Option<PathBuf>,
    pub startup_timeout: Duration,
    /// The run the session belongs to (empty when it is not a run's): what a launch that ends
    /// before it is a session records its own retirement under.
    pub run_id: String,
    /// Set for a disposable auxiliary session (title, routing, escalation review); see
    /// [`AuxiliaryLaunch`].
    pub auxiliary: Option<AuxiliaryLaunch>,
    /// The launch is the sign-in of a staging store (`sign_in.rs`): after `hello` the bridge is sent
    /// `login`, not `start`, and runs the CLI's own login. There is no session, and the store holds
    /// no credential yet, so nothing is judged or taken a generation of.
    pub(super) login: bool,
    /// Where the relay's socket is made, when it is not below `work_dir`: a unix socket path is
    /// at most 107 bytes, and a sign-in's work areas are below the config directory, which can be
    /// long. The socket's directory is the caller's (made private by it). On macOS, where the
    /// relay is a loopback listener, the boundary's Unix probe takes this name instead (ADR 0053
    /// D3).
    pub(super) relay_socket: Option<PathBuf>,
    /// The launch is the check of a changed credential over a running session's store
    /// (`prove_again`). Its tree is taken at `hello`, and a launch that is refused after the
    /// process started retires it (and records the outcome as a fixed kind) before it returns:
    /// `prove_again` removes the check's area only once the tree is confirmed gone.
    pub(super) reverify: bool,
}

/// What makes a launch an auxiliary one. It is never a resident run's session: it serves no host
/// tool, is never resumed, and a credential that changes under it ends it (no second launch to
/// prove the new one).
#[derive(Clone)]
pub struct AuxiliaryLaunch {
    /// The JSON schema of the answer (an escalation review); `None` for a plain answer.
    pub output_schema: Option<serde_json::Value>,
    /// The web-search session: the CLI's own `WebSearch` is its one built-in tool.
    pub search: bool,
    /// The SDK session this one forks (`/btw`): its tools are the host's catalog, none of which it
    /// ever runs.
    pub fork_of: Option<String>,
    /// Flipped to `true` when whoever asked no longer wants the launch. Until the process guard
    /// commits the spawn, this vetoes it: no child exists afterwards.
    pub cancel: tokio::sync::watch::Receiver<bool>,
    /// The launch is vetoed, too, once this instant has passed before the commit.
    pub deadline: tokio::time::Instant,
}

impl BridgeConfig {
    /// An offline launch: loopback mock upstream, the CLI's own MCP timeout. A
    /// ledger is required, so there is no start that the core cannot account for.
    pub fn offline(
        bundle: BridgeBundle,
        work_dir: PathBuf,
        model: String,
        system_prompt: String,
        catalog: Vec<CatalogTool>,
        ledger: SpawnLedger,
        upstream: LoopbackUpstream,
    ) -> Self {
        Self::with_launch(
            bundle,
            work_dir,
            model,
            system_prompt,
            catalog,
            ledger,
            AuthLaunch::Offline(upstream),
        )
    }

    /// A live launch: the dedicated profile's credential store and the official destinations.
    /// No dummy credential and no mock CA exist on this path.
    pub fn live(
        bundle: BridgeBundle,
        work_dir: PathBuf,
        model: String,
        system_prompt: String,
        catalog: Vec<CatalogTool>,
        ledger: SpawnLedger,
        profile: LiveProfile,
    ) -> Self {
        Self::with_launch(
            bundle,
            work_dir,
            model,
            system_prompt,
            catalog,
            ledger,
            AuthLaunch::Live(profile),
        )
    }

    fn with_launch(
        bundle: BridgeBundle,
        work_dir: PathBuf,
        model: String,
        system_prompt: String,
        catalog: Vec<CatalogTool>,
        ledger: SpawnLedger,
        launch: AuthLaunch,
    ) -> Self {
        Self {
            bundle,
            work_dir,
            model,
            system_prompt,
            catalog,
            mcp_timeout_ms: DEFAULT_MCP_TIMEOUT_MS,
            max_output_tokens: None,
            effort: None,
            session_id: uuid::Uuid::new_v4().to_string(),
            resume: false,
            system_snapshot: true,
            config_dir: None,
            launch,
            ledger,
            bwrap_program: None,
            startup_timeout: Duration::from_secs(60),
            run_id: String::new(),
            auxiliary: None,
            login: false,
            relay_socket: None,
            reverify: false,
        }
    }
}

/// What the bridge reported about the versions it runs and the namespace it found.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgeIdentity {
    pub bridge: String,
    pub node: String,
    pub sdk: String,
    pub claude_code: String,
    /// SHA-256 of the `sdk.mjs` the bridge imported.
    pub sdk_sha256: String,
    /// SHA-256 of the Claude Code executable the bundle pins (checked when the bundle was opened).
    pub cli_sha256: String,
    pub isolation: Isolation,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReadyInfo {
    /// Claude Code's PID inside the bridge's PID namespace.
    pub cli_pid: Option<u32>,
    pub mcp_timeout_ms: u64,
    pub mcp_servers: Vec<McpServerStatus>,
    /// What the CLI reported about its account when it became ready.
    pub account: AccountReport,
    /// The model ids the CLI offers, as `ready` reported them.
    pub models: Vec<String>,
    /// What the CLI said about reasoning effort per model, as `ready` reported it.
    pub efforts: EffortReport,
    /// What the service showed about the credential (a live launch only).
    pub proof: Option<AccountProof>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupTimings {
    /// SHA-256 of the Claude Code executable.
    pub bundle_verify: Duration,
    /// Sandbox probe, relay start and process spawn until the bridge's `hello`.
    pub launch_to_hello: Duration,
    /// `start` frame until `ready` (bridge-reported: Claude Code up and the MCP server connected).
    pub start_to_ready: Duration,
    /// `bundle_verify` excluded: everything from the first launch step to `ready`.
    pub launch_to_ready: Duration,
}

/// A safety valve for the tree to disappear after the kill, not a success condition: it is
/// polled because the tree's members are not children of the host.
pub const RETIRE_DEADLINE: Duration = Duration::from_secs(30);

pub struct BridgeSession {
    child: OwnedChild,
    /// `None` once the session is retired: nothing can be written to the old session again.
    stdin: Option<ChildStdin>,
    reader: FrameReader<ChildStdout>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_task: tokio::task::JoinHandle<()>,
    relay: Arc<EgressRelay>,
    /// A live session's pinned store and the generation the account was shown for.
    guard: Option<CredentialGuard>,
    pending: BTreeSet<String>,
    identity: BridgeIdentity,
    ready: ReadyInfo,
    timings: StartupTimings,
    /// The bridge process as it was when it started (PID and start time), or why that could
    /// not be observed. It names the tree that [`retire`](Self::retire) takes.
    root: Result<ProcId, String>,
    /// The tree taken before the first kill, kept across retries and cancelled attempts.
    watch: Option<TreeWatch>,
    /// The tree could not be taken before the kill; no later look can make up for that.
    tree_unknown: Option<String>,
    /// The guard confirmed the group stopped (leader waited for). Not the end of the tree.
    stopped: bool,
    /// The tree is confirmed gone.
    retired: Option<Retired>,
    /// The count of this session's tree (see [`super::resident`]), returned when the session is
    /// dropped. `None` once it was handed to the session that takes the tree's place.
    permit: Option<ResidentPermit>,
    /// The guard could not confirm the stop of the tree: its count is kept at the drop.
    unconfirmed: bool,
    /// macOS: the `boundary` frame sent before `hello`, and the probes it names, which must not
    /// be reached (ADR 0053 D3). `None` on Linux.
    boundary: Option<(super::protocol::BoundaryFrame, probes::BoundaryProbes)>,
    /// What the `start` or `login` frame names the child's directories.
    paths: ChildPaths,
    /// The launch the product client recorded for this session (see [`super::stop`]), which the
    /// check of a changed credential marks its record for. `None` for every other launch.
    launched: Option<stop::Launched>,
    /// The bridge reported `ready`, whatever the host made of it.
    ready_received: bool,
}

impl BridgeSession {
    /// Launches and handshakes. Any failure kills what was started; there is no
    /// weaker retry, and a missing bubblewrap, relay or bundle never falls back
    /// to an unsandboxed or networked launch.
    ///
    /// Not a product path: the tree is counted but never refused by the limit on resident
    /// sessions (a measurement or a test starts it). The product client admits under the limit
    /// before it creates anything and uses `start_admitted`.
    ///
    /// # Errors
    /// See [`BridgeError`].
    pub async fn start(config: BridgeConfig) -> Result<Self, BridgeError> {
        Self::start_admitted(config, ResidentPermit::counted()).await
    }

    /// [`start`](Self::start) for a tree that was admitted (or counted) by `permit`, which the
    /// session returns when it is dropped. The product client admits before it creates anything
    /// of the launch.
    ///
    /// # Errors
    /// See [`BridgeError`].
    pub(super) async fn start_admitted(
        config: BridgeConfig,
        permit: ResidentPermit,
    ) -> Result<Self, BridgeError> {
        Self::start_traced(config, permit, &mut StartTrace::default()).await
    }

    /// [`start_admitted`](Self::start_admitted), telling `trace` what a failed start did.
    ///
    /// # Errors
    /// See [`BridgeError`].
    pub(super) async fn start_traced(
        config: BridgeConfig,
        permit: ResidentPermit,
        trace: &mut StartTrace,
    ) -> Result<Self, BridgeError> {
        Self::start_over(config, None, permit, trace).await
    }

    /// [`start`](Self::start) over a store that is already pinned (the one a running session
    /// holds), instead of opening the profile's path again: whatever sits at the path now is
    /// not what this launch is for. `None` pins the profile's path, as a first launch does.
    async fn start_over(
        config: BridgeConfig,
        pinned: Option<Arc<PreparedStore>>,
        permit: ResidentPermit,
        trace: &mut StartTrace,
    ) -> Result<Self, BridgeError> {
        let verifying = config.bundle.clone();
        let verify_started = Instant::now();
        tokio::task::spawn_blocking(move || verifying.verify_cli())
            .await
            .map_err(|error| BridgeError::Spawn(std::io::Error::other(error)))??;
        let bundle_verify = verify_started.elapsed();

        let launch_started = Instant::now();
        let config_dir = config
            .config_dir
            .clone()
            .unwrap_or_else(|| config.work_dir.join("config"));
        let relay_dir = relay_dir_of(&config.work_dir, pinned.is_some() || config.login);
        let relay_socket = config
            .relay_socket
            .clone()
            .unwrap_or_else(|| relay_dir.join("e.sock"));
        create_private_dir(&config_dir).map_err(BridgeError::Spawn)?;
        if config.relay_socket.is_none() {
            create_private_dir(&relay_dir).map_err(BridgeError::Spawn)?;
        }
        // Before the relay, the sandbox or any process exists: the store of a live launch is
        // opened by its plain path and judged through that one descriptor, which is kept for
        // as long as the session lives. A store that cannot be used refuses the run here.
        let store = match (&config.launch, pinned) {
            (AuthLaunch::Live(_), Some(store)) => Some(store),
            (AuthLaunch::Live(profile), None) => Some(Arc::new(profile.pin(&config_dir)?)),
            (AuthLaunch::Offline(_), _) => None,
        };
        // One relay for the whole logical launch, also across the one restart below: the
        // socket is not unlinked and made again between attempts, and what the relay allowed
        // (the refresh host of the first attempt) stays in its statistics.
        // On macOS the relay is the host's loopback listener, held for the launch (ADR 0053 D3).
        #[cfg(target_os = "macos")]
        let relay = {
            let _ = relay_socket;
            EgressRelay::start_loopback(config.launch.egress_policy(), config.launch.connector())
        };
        #[cfg(not(target_os = "macos"))]
        let relay = EgressRelay::start(
            relay_socket,
            config.launch.egress_policy(),
            config.launch.connector(),
        );
        let relay = Arc::new(relay.map_err(BridgeError::Spawn)?);

        if config.login {
            // The sign-in of a staging store: the store holds no credential yet, so there is
            // no generation to take and no entry list to judge, and one attempt is all there
            // is (a failed login is the person's to repeat).
            return Self::launch(
                &config,
                &config_dir,
                relay,
                store,
                bundle_verify,
                launch_started,
                permit,
                trace,
            )
            .await;
        }

        let mut restarted = false;
        // One logical launch is one tree at a time: the restart below takes over the count of the
        // attempt it retired.
        let mut permit = Some(permit);
        loop {
            // Before Claude Code can exist: the store's entries are judged, the run's old
            // account record goes, and the generation of the credential file is taken.
            let before = match (&config.launch, &store) {
                (AuthLaunch::Live(profile), Some(store)) => {
                    Some(profile.begin_attempt(store, &config_dir)?)
                }
                _ => None,
            };
            let mut session = Self::launch(
                &config,
                &config_dir,
                Arc::clone(&relay),
                store.clone(),
                bundle_verify,
                launch_started,
                permit.take().expect("a permit for each attempt"),
                trace,
            )
            .await?;
            let (Some(before), Some(store)) = (before, &store) else {
                return Ok(session);
            };
            // The account was shown for the credential Claude Code read. If the credential
            // file is another version now (a refresh happened while it started), the proof is
            // not for this generation: nothing was handed to the session yet, so it is
            // stopped and started once more, and the second start asks the service again.
            match store.generation() {
                Some(after) if after == before => {
                    // A launch that stops on a refresh (the measurement) never checks again.
                    let again = match &config.launch {
                        AuthLaunch::Live(profile)
                            if !profile.stops_on_refresh() && config.auxiliary.is_none() =>
                        {
                            Some(Box::new(config.clone()))
                        }
                        _ => None,
                    };
                    session.guard = Some(CredentialGuard {
                        store: Arc::clone(store),
                        generation: before,
                        refused: false,
                        again,
                    });
                    return Ok(session);
                }
                Some(_)
                    if !restarted
                        && config.auxiliary.is_none()
                        && !matches!(&config.launch,
                            AuthLaunch::Live(profile) if profile.stops_on_refresh()) =>
                {
                    restarted = true;
                    session
                        .retire_recorded(&config.run_id, config.reverify)
                        .await
                        .map_err(BridgeError::FirstAttemptNotGone)?;
                    trace.note_retired(&session);
                    permit = session.permit.take();
                }
                Some(_) => {
                    return Err(session
                        .refuse_recorded(
                            AuthRefusal::CredentialGenerationChanged.into(),
                            &config,
                            trace,
                        )
                        .await);
                }
                None => {
                    return Err(session
                        .refuse_recorded(
                            AuthRefusal::CredentialGenerationUnverifiable.into(),
                            &config,
                            trace,
                        )
                        .await);
                }
            }
        }
    }

    /// One launch: sandbox, bridge process, handshake and the checks of what `ready` reports.
    /// Any failure kills what was started.
    #[allow(clippy::too_many_arguments)]
    async fn launch(
        config: &BridgeConfig,
        config_dir: &std::path::Path,
        relay: Arc<EgressRelay>,
        store: Option<Arc<PreparedStore>>,
        bundle_verify: Duration,
        launch_started: Instant,
        permit: ResidentPermit,
        trace: &mut StartTrace,
    ) -> Result<Self, BridgeError> {
        // Counted before anything that can create a process: what follows may leave one even
        // when it fails.
        trace.enter();
        let spawn_ledger = config.ledger.clone();
        let boundary = launch_boundary(config, &relay)?;
        let (mut command, paths) =
            sandboxed_command(config, config_dir, &relay, store.as_deref()).await?;
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Noted before the spawn is tried: a spawn that returns an error does not prove that no
        // process exists (the child's exec can be confirmed and its monitoring still fail to
        // start, which is reported as an error with the cleanup unconfirmed).
        super::hub::note_spawn_attempted(&config.run_id);
        if super::spawn_fails_for_tests() {
            return Err(BridgeError::Spawn(std::io::Error::other(
                "the spawn failed, as a test made it",
            )));
        }
        #[cfg(feature = "live-test-endpoints")]
        super::wait_at_spawn_for_tests().await;
        let spawned = match &config.auxiliary {
            // The owner of an auxiliary request can still withdraw it here: a cancel or a
            // deadline before the guard commits the spawn leaves no child at all.
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            Some(_) => {
                return Err(BridgeError::Spawn(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "an auxiliary Claude Agent SDK launch needs Linux or macOS",
                )));
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Some(auxiliary) => {
                OwnedChild::spawn_blocking_until(
                    spawn_ledger,
                    ChildKind::ClaudeAgentSdk,
                    command,
                    auxiliary.cancel.clone(),
                    auxiliary.deadline,
                )
                .await
            }
            None => {
                OwnedChild::spawn_blocking(
                    Some(spawn_ledger),
                    ChildKind::ClaudeAgentSdk,
                    Some("claude-agent-sdk".to_owned()),
                    command,
                )
                .await
            }
        };
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                // A launch that failed may have left a tree that nobody confirmed gone.
                if sandbox::owned::launch_cleanup_unconfirmed(&error) {
                    permit.keep_counted();
                }
                return Err(BridgeError::Spawn(error));
            }
        };

        let taken = (child.take_stdin(), child.take_stdout(), child.take_stderr());
        let (Some(stdin), Some(stdout), Some(mut stderr)) = taken else {
            if stop_child(&mut child).await.is_err() {
                permit.keep_counted();
            }
            return Err(BridgeError::Startup("bridge pipes are missing".to_owned()));
        };
        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let tail = Arc::clone(&stderr_tail);
        // A live child's stderr can carry credentials or account data: it is drained and
        // dropped, never kept, so no error, log or diagnostic can hold it.
        let keep_stderr = !config.launch.is_live();
        let stderr_task = tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            while let Ok(read) = stderr.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                if !keep_stderr {
                    continue;
                }
                if let Ok(mut tail) = tail.lock() {
                    tail.extend_from_slice(&chunk[..read]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                    tail.drain(..excess);
                }
            }
        });

        let root = child
            .id()
            .ok_or_else(|| "the bridge has no pid".to_owned())
            .and_then(|pid| TreeWatch::identify(&HostProc, pid));
        let mut session = Self {
            child,
            stdin: Some(stdin),
            reader: FrameReader::new(stdout),
            stderr_tail,
            stderr_task,
            relay,
            guard: None,
            pending: BTreeSet::new(),
            identity: BridgeIdentity {
                bridge: String::new(),
                node: String::new(),
                sdk: String::new(),
                claude_code: String::new(),
                sdk_sha256: String::new(),
                cli_sha256: String::new(),
                isolation: Isolation {
                    interfaces: Vec::new(),
                    direct: Default::default(),
                },
            },
            ready: ReadyInfo {
                cli_pid: None,
                mcp_timeout_ms: 0,
                mcp_servers: Vec::new(),
                account: AccountReport::default(),
                models: Vec::new(),
                efforts: EffortReport::NotReported,
                proof: None,
            },
            timings: StartupTimings {
                bundle_verify,
                launch_to_hello: Duration::ZERO,
                start_to_ready: Duration::ZERO,
                launch_to_ready: Duration::ZERO,
            },
            root,
            watch: None,
            tree_unknown: None,
            stopped: false,
            retired: None,
            permit: Some(permit),
            unconfirmed: false,
            boundary,
            paths,
            launched: None,
            ready_received: false,
        };
        let identity = store.as_ref().map(|store| store.identity());
        match session
            .handshake(config, launch_started, identity.as_ref())
            .await
        {
            Ok(()) => {
                session.pin_tree();
                Ok(session)
            }
            // The check of a changed credential retires its tree before anything of its area
            // is removed: the group kill and the leader's reap do not wait for the processes of
            // its namespace. The permit goes back with the session, after the retirement.
            Err(error) if config.reverify => {
                Err(session.refuse_recorded(error, config, trace).await)
            }
            // A launch with a launch record retires a tree it refuses after `ready`, so that the
            // record can say that it is gone. A failure before `ready` stays unproven.
            Err(error) if trace.retire_refusals && session.ready_received => {
                Err(session.refuse_recorded(error, config, trace).await)
            }
            Err(error) => {
                // A refusal is reported even when the guard could not confirm the stop; the
                // failed stop is not hidden.
                if let Err(stop) = stop_child(&mut session.child).await {
                    session.unconfirmed = true;
                    tracing::warn!(%stop, "the guard could not confirm the stop of a refused bridge launch");
                }
                Err(error)
            }
        }
    }

    async fn handshake(
        &mut self,
        config: &BridgeConfig,
        launch_started: Instant,
        store: Option<&StoreIdentity>,
    ) -> Result<(), BridgeError> {
        let deadline = config.startup_timeout;
        if let Some((frame, _)) = &self.boundary {
            let frame = HostFrame::Boundary(Box::new(frame.clone()));
            self.send(&frame).await?;
        }
        let hello = tokio::time::timeout(deadline, self.read_frame())
            .await
            .map_err(|_| BridgeError::Timeout)??;
        // The bridge's first frame ends the window of the macOS boundary's probes: whatever
        // reached them before it is counted, and nothing is listened for after it.
        let probed = self
            .boundary
            .take()
            .map_or(Ok(()), |(_, probes)| probes.close());
        // A refused check retires its tree, and a bridge that reports a fatal error exits by itself:
        // the tree has to be taken while it is there.
        if config.reverify {
            self.pin_tree();
        }
        let BridgeFrame::Hello {
            protocol,
            bridge,
            node,
            sdk,
            claude_code,
            sdk_sha256,
            isolation,
        } = hello
        else {
            return Err(match hello {
                BridgeFrame::Fatal { code, message, .. } => BridgeError::Fatal { code, message },
                other => BridgeError::Startup(format!("expected hello, got {other:?}")),
            });
        };
        probed?;
        let bundle = &config.bundle;
        check_protocol(protocol)?;
        if sdk != bundle.sdk_version() || claude_code != bundle.claude_code_version() {
            return Err(BridgeError::Startup(format!(
                "bridge runs SDK {sdk} / Claude Code {claude_code}, the bundle pins {} / {}",
                bundle.sdk_version(),
                bundle.claude_code_version()
            )));
        }
        super::limits::ensure_table_matches(&claude_code).map_err(BridgeError::Startup)?;
        let expected_node = format!("v{}", bundle.node_version());
        if node != expected_node {
            return Err(BridgeError::Startup(format!(
                "bridge runs Node {node}, the bundle pins {expected_node}"
            )));
        }
        self.identity = BridgeIdentity {
            bridge,
            node,
            sdk,
            claude_code,
            sdk_sha256,
            cli_sha256: bundle.cli_sha256().to_owned(),
            isolation,
        };
        self.timings.launch_to_hello = launch_started.elapsed();

        if config.login {
            self.send(&HostFrame::Login(Box::new(LoginFrame {
                protocol: PROTOCOL_VERSION,
                cli: CliLaunch {
                    path: bundle.cli().to_string_lossy().into_owned(),
                    library_path: bundle
                        .library_path()
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                },
                auth: config.launch.auth_start(store, &self.paths.auth_dir),
                cwd: self.paths.cwd.clone(),
                config_dir: self.paths.config_dir.clone(),
                home: self.paths.home.clone(),
                tmp_dir: self.paths.tmp_dir.clone(),
                relay_socket: self
                    .relay
                    .socket_path()
                    .map(|_| SANDBOX_RELAY_SOCKET.to_owned()),
            })))
            .await?;
            return Ok(());
        }

        let start_sent = Instant::now();
        self.send(&HostFrame::Start(Box::new(StartFrame {
            protocol: PROTOCOL_VERSION,
            model: config.model.clone(),
            system_prompt: config.system_prompt.clone(),
            catalog: config.catalog.clone(),
            mcp_timeout_ms: config.mcp_timeout_ms,
            max_output_tokens: config.max_output_tokens,
            effort: config.effort.clone(),
            session_id: config.session_id.clone(),
            resume: config.resume,
            system_snapshot: config.system_snapshot,
            cli: CliLaunch {
                path: bundle.cli().to_string_lossy().into_owned(),
                library_path: bundle
                    .library_path()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            },
            auth: config.launch.auth_start(store, &self.paths.auth_dir),
            cwd: self.paths.cwd.clone(),
            config_dir: self.paths.config_dir.clone(),
            home: self.paths.home.clone(),
            tmp_dir: self.paths.tmp_dir.clone(),
            relay_socket: self
                .relay
                .socket_path()
                .map(|_| SANDBOX_RELAY_SOCKET.to_owned()),
            auxiliary: config.auxiliary.as_ref().map(|auxiliary| AuxiliaryStart {
                output_schema: auxiliary.output_schema.clone(),
                search: auxiliary.search,
                fork_of: auxiliary.fork_of.clone(),
            }),
        })))
        .await?;
        let ready = tokio::time::timeout(deadline, self.read_frame())
            .await
            .map_err(|_| BridgeError::Timeout)??;
        match ready {
            BridgeFrame::Ready {
                cli_pid,
                mcp_timeout_ms,
                mcp_servers,
                account,
                models,
                model_efforts,
                proof,
                ..
            } => {
                self.ready_received = true;
                let plain_auxiliary = config
                    .auxiliary
                    .as_ref()
                    .is_some_and(|auxiliary| auxiliary.fork_of.is_none());
                if plain_auxiliary {
                    if !mcp_servers.is_empty() {
                        return Err(BridgeError::CatalogMismatch(format!(
                            "an auxiliary session reported {} MCP servers, expected none",
                            mcp_servers.len()
                        )));
                    }
                } else {
                    verify_effective_catalog(&config.catalog, &mcp_servers)?;
                }
                // The account and the kind of sign-in are matched before the host can hand
                // the session any input: a refusal here has sent nothing.
                if let AuthLaunch::Live(profile) = &config.launch
                    && let Err(refusal) = profile.verify(&account, proof.as_ref(), &config.run_id)
                {
                    return Err(refusal.into());
                }
                let efforts = EffortReport::parse(model_efforts.as_ref());
                #[cfg(feature = "live-test-endpoints")]
                let efforts = super::efforts::overridden_report(
                    &config.run_id,
                    config.reverify,
                    config.auxiliary.is_none() && !config.login,
                )
                .unwrap_or(efforts);
                self.ready = ReadyInfo {
                    cli_pid,
                    mcp_timeout_ms,
                    mcp_servers,
                    account,
                    models,
                    efforts,
                    proof,
                };
                self.timings.start_to_ready = start_sent.elapsed();
                self.timings.launch_to_ready = launch_started.elapsed();
                Ok(())
            }
            BridgeFrame::Fatal { code, .. } if code == "auth_store_changed" => {
                Err(AuthRefusal::StoreChanged.into())
            }
            BridgeFrame::Fatal { code, message, .. } => Err(BridgeError::Fatal { code, message }),
            other => Err(BridgeError::Startup(format!(
                "expected ready, got {other:?}"
            ))),
        }
    }

    /// Hands the pasted authorization code to the sign-in CLI (a login launch only). The bridge
    /// takes one, after the URL.
    pub(super) async fn send_login_code(
        &mut self,
        code: super::protocol::LoginCodeText,
    ) -> Result<(), BridgeError> {
        self.send(&HostFrame::LoginCode { code }).await
    }

    async fn send(&mut self, frame: &HostFrame) -> Result<(), BridgeError> {
        let bytes = encode(frame)?;
        self.write_bytes(&bytes).await
    }

    /// Writes one block stream. The whole stream is validated and encoded first, so a
    /// stream that is incomplete, out of order or over a limit writes nothing.
    async fn send_stream(&mut self, frames: &[HostFrame]) -> Result<(), BridgeError> {
        let bytes = encode_stream(frames)?;
        self.write_gated(&bytes, None).await
    }

    /// Whether the credential is still the version the session's account was shown for. A
    /// live session only; an offline one has no generation.
    ///
    /// A credential that changed is not refused outright: the official CLI rotates it when the
    /// access token ages, and that is the normal case. The same store, in its new version, is
    /// shown to the service once more by a second launch of Claude Code (see
    /// [`prove_again`](Self::prove_again)) and matched like the first. The check that ends this
    /// function is synchronous and the write follows it without awaiting, so what is written is
    /// written under the version that was proven. Only one such check is made per hand-over: a
    /// credential that changes again while it is checked is refused, not followed.
    async fn credential_gate(&mut self) -> Result<(), BridgeError> {
        let Some(guard) = self.guard.as_mut() else {
            return Ok(());
        };
        if guard.refused {
            return Err(AuthRefusal::CredentialGenerationChanged.into());
        }
        let detected = match guard.store.generation() {
            Some(now) if now == guard.generation => return Ok(()),
            Some(now) => now,
            None => {
                guard.refused = true;
                return Err(AuthRefusal::CredentialGenerationUnverifiable.into());
            }
        };
        let Some(again) = guard.again.clone() else {
            guard.refused = true;
            return Err(AuthRefusal::CredentialGenerationChanged.into());
        };
        let store = Arc::clone(&guard.store);
        // Not marked refused yet: a hand-over that is cancelled while the check runs has
        // written nothing and checks again when it is made again.
        let proven = Self::prove_again(&again, store, detected, self.launched.clone()).await;
        let Some(guard) = self.guard.as_mut() else {
            return Ok(());
        };
        let error: BridgeError = match (proven, guard.store.generation()) {
            (Ok(()), Some(now)) if now == detected => {
                guard.generation = now;
                return Ok(());
            }
            (Ok(()), Some(_)) => AuthRefusal::CredentialGenerationChanged.into(),
            (Ok(()), None) => AuthRefusal::CredentialGenerationUnverifiable.into(),
            (Err(error), _) => error,
        };
        guard.refused = true;
        Err(error)
    }

    /// Asks the service who the credential that is stored now belongs to, as the first launch
    /// did: a launch of Claude Code of its own over the same pinned store (the descriptor the
    /// session holds, not the profile's path), with a run area of its own and no conversation
    /// (no transcript, no session of the run), that reads the credential file, fetches
    /// `GET /api/oauth/profile` with that bearer and reports it. It sends no input, so nothing
    /// reaches `/v1/messages`. The launch goes through the same isolation, relay, ledger,
    /// deadline and retirement as any other, and is gone (confirmed) before this returns.
    /// Account, plan login and Extra Usage are matched against what the run was bound to, as at
    /// the first launch. It does not start again when the credential changes under it, and the
    /// version it shows an account for must be `detected`, the one that made the check
    /// necessary: a credential that changed in between is refused, so one is never chased.
    ///
    /// The area of the check is removed only once its process tree is confirmed gone: the
    /// processes of its namespace are outside the group the guard kills and stop a moment after
    /// it, and they write below the area. A tree that is not confirmed gone leaves the area (a
    /// refusal as unverifiable, with the fixed reason); an area that cannot be removed is named
    /// in a warning and in the refusal, and a check that passed stays passed.
    ///
    /// When the session has a launch record (`launched`), the check marks it before its tree is
    /// started and writes the session's own record back once the check's tree is confirmed gone,
    /// also for a check that failed to start but spawned nothing or had its tree confirmed gone
    /// after `ready` (see [`stop::mark_check`] and [`StartTrace`]); a record that cannot be
    /// written or removed refuses the check before anything is spawned.
    async fn prove_again(
        config: &BridgeConfig,
        store: Arc<PreparedStore>,
        detected: Generation,
        launched: Option<stop::Launched>,
    ) -> Result<(), BridgeError> {
        let mut config = config.clone();
        config.launch = match config.launch {
            AuthLaunch::Live(profile) => AuthLaunch::Live(profile.stopping_on_refresh()),
            other => other,
        };
        config.reverify = true;
        let profile = match &config.launch {
            AuthLaunch::Live(profile) => Some(profile.dir().to_path_buf()),
            AuthLaunch::Offline(_) => None,
        };
        let area = reverify_area(&config.work_dir);
        let notes: Vec<String> = remove_check_area(&area, profile.as_deref())
            .into_iter()
            .collect();
        config.work_dir = area.clone();
        config.config_dir = None;
        config.session_id = uuid::Uuid::new_v4().to_string();
        config.resume = false;
        let run_id = config.run_id.clone();
        // A check over a running session's store has the core's one slot for checks, apart from
        // the limit on resident sessions: a full table cannot refuse the check of a run that holds
        // a place, and the check never takes the place of the next session.
        let slot = ResidentPermit::check().await;
        // The record is marked or removed before the check's tree can exist, or the check is not
        // started. Its claim is held to the end of this function: a check that does not finish
        // (an error, a cancellation) writes nothing back.
        let mark = launched.as_ref().map(stop::mark_check).transpose();
        #[cfg(feature = "live-test-endpoints")]
        if mark.is_ok() {
            super::wait_at_credential_check_for_tests().await;
        }
        let ended = match mark {
            Err(stop::RecordRefused) => {
                drop(slot);
                Err(BridgeError::Spawn(std::io::Error::other(
                    stop::RECORD_REFUSED,
                )))
            }
            Ok(mark) => {
                let mut trace = StartTrace::default();
                match Self::start_over(config, Some(store), slot, &mut trace).await {
                    Ok(mut check) => {
                        let proven = check.guard.as_ref().map(|guard| guard.generation);
                        match check.retire_recorded(&run_id, true).await {
                            Ok(_) => {
                                // The check's tree is confirmed gone, whatever the credential's
                                // result: the session's own record is written back.
                                if let (Some(mark), Some(launched)) = (mark, &launched) {
                                    stop::finish_check(mark, launched);
                                }
                                if proven == Some(detected) {
                                    Ok(Ok(()))
                                } else if proven.is_some() {
                                    Ok(Err(AuthRefusal::CredentialGenerationChanged))
                                } else {
                                    Ok(Err(AuthRefusal::CredentialGenerationUnverifiable))
                                }
                            }
                            Err(retire) => {
                                check.stop_after_refusal().await;
                                Err(BridgeError::CheckNotRetired {
                                    error: Box::new(
                                        AuthRefusal::CredentialGenerationUnverifiable.into(),
                                    ),
                                    why: NotRetired::of(&retire),
                                })
                            }
                        }
                    }
                    Err(error) => {
                        if trace.end().accounted_for()
                            && let (Some(mark), Some(launched)) = (mark, &launched)
                        {
                            stop::finish_check(mark, launched);
                        }
                        Err(error)
                    }
                }
            }
        };
        conclude(&area, profile.as_deref(), ended, notes)
    }

    /// The one place an authenticated data stream (a turn, a queued input, a tool result) is
    /// written: the credential is checked first, the stream is written whole or not at all,
    /// and `answered` (the call this stream answers) leaves the pending list in between.
    async fn write_gated(
        &mut self,
        bytes: &[u8],
        answered: Option<&str>,
    ) -> Result<(), BridgeError> {
        if let Err(error) = self.credential_gate().await {
            self.stop_after_refusal().await;
            return Err(error);
        }
        if let Some(call_id) = answered {
            self.pending.remove(call_id);
        }
        #[cfg(feature = "live-test-endpoints")]
        if let Some(split) = self
            .launched
            .as_ref()
            .and_then(|launched| super::take_write_split(&launched.run_id))
        {
            return self
                .write_split_for_tests(bytes, answered.is_some(), &split)
                .await;
        }
        self.write_bytes(bytes).await
    }

    /// Tests only: the write of [`Self::write_gated`] in two halves, the second written once the
    /// test lets it (see [`super::WriteSplit`]).
    #[cfg(feature = "live-test-endpoints")]
    async fn write_split_for_tests(
        &mut self,
        bytes: &[u8],
        carries_result: bool,
        split: &super::WriteSplit,
    ) -> Result<(), BridgeError> {
        let (first, rest) = bytes.split_at(bytes.len() / 2);
        self.write_bytes(first).await?;
        split.first_half_out(carries_result);
        split.wait_for_release().await;
        let written = self.write_bytes(rest).await;
        split.rest_done(written.is_err());
        written
    }

    /// [`retire`](Self::retire), and its outcome is noted for the run: a launch that ends here
    /// is no session, so nothing else would tell whoever ends the run what became of its tree.
    /// For the check of a changed credential (`reverify`) the note is a fixed kind only (see
    /// [`retirement_record`]); the returned outcome is the full one.
    async fn retire_recorded(
        &mut self,
        run_id: &str,
        reverify: bool,
    ) -> Result<Retired, RetireError> {
        let outcome = self.retire().await;
        if !run_id.is_empty() {
            super::hub::note_launch_retirement(
                run_id,
                outcome
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| retirement_record(error, reverify)),
            );
        }
        outcome
    }

    /// A launch that is refused for its credential after the child started: its tree is retired
    /// and observed gone (and noted), or, when that cannot be done, stopped and reaped. Returns
    /// `error`; for the check of a changed credential, one whose tree was not confirmed gone is
    /// marked as such (`CheckNotRetired`), for `prove_again` to leave its area alone.
    async fn refuse_recorded(
        &mut self,
        error: BridgeError,
        config: &BridgeConfig,
        trace: &mut StartTrace,
    ) -> BridgeError {
        let Err(retire) = self.retire_recorded(&config.run_id, config.reverify).await else {
            // A failure before `ready` proves nothing about the launch, its tree retired or not.
            if self.ready_received {
                trace.note_retired(self);
            }
            return error;
        };
        self.stop_after_refusal().await;
        if config.reverify {
            BridgeError::CheckNotRetired {
                error: Box::new(error),
                why: NotRetired::of(&retire),
            }
        } else {
            error
        }
    }

    /// A refused session never writes again: its tree is stopped and reaped.
    async fn stop_after_refusal(&mut self) {
        if let Err(stop) = self.kill().await {
            tracing::warn!(%stop, "the guard could not confirm the stop of a session refused for its credential");
        }
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), BridgeError> {
        let stdin = self.stdin.as_mut().ok_or(BridgeError::Retired)?;
        stdin.write_all(bytes).await.map_err(ProtocolError::Io)?;
        stdin.flush().await.map_err(ProtocolError::Io)?;
        Ok(())
    }

    /// The next frame, or the relay's failure once it has stopped accepting: a session whose
    /// relay is gone is not reported as running.
    async fn read_frame(&mut self) -> Result<BridgeFrame, BridgeError> {
        let frame = tokio::select! {
            biased;
            why = self.relay.failed() => return Err(BridgeError::Relay(why)),
            frame = self.reader.read() => frame?,
        };
        match frame {
            Some(frame) => Ok(frame),
            None => Err(BridgeError::Eof {
                stderr_tail: self.stderr_tail_text(),
            }),
        }
    }

    /// The next frame from the bridge. A `ToolCall` becomes a pending call the
    /// host must answer; a `Fatal` means the Claude Code child is already dead.
    ///
    /// # Errors
    /// The pipe broke, ended, or carried something that is not a frame.
    pub async fn next_frame(&mut self) -> Result<BridgeFrame, BridgeError> {
        let frame = self.read_frame().await?;
        if let BridgeFrame::ToolCall { call_id, .. } = &frame {
            self.pending.insert(call_id.clone());
        }
        Ok(frame)
    }

    /// Gives the session the record of the launch that started it, so that the check of a
    /// changed credential keeps it right (see [`stop`]).
    pub(super) fn set_launched(&mut self, launched: stop::Launched) {
        self.launched = Some(launched);
    }

    /// Takes the tree while the bridge runs, right after it is ready: its processes and the
    /// init of its PID namespace, which is what [`retire`](Self::retire) relies on to know
    /// the tree's end. A failed look is left to the retirement, which tries again while the
    /// bridge still runs, and otherwise reports the tree as unknown.
    fn pin_tree(&mut self) {
        if let Ok(root) = &self.root {
            self.watch = TreeWatch::take(&HostProc, *root).ok();
        }
    }

    /// Starts one turn on the resident session with a text input.
    ///
    /// # Errors
    /// The pipe is closed.
    pub async fn send_turn(&mut self, turn_id: &str, text: &str) -> Result<(), BridgeError> {
        self.send_turn_blocks(
            turn_id,
            &[ToolContent::Text {
                text: text.to_owned(),
            }],
        )
        .await
    }

    /// Starts one turn with ordered text and image blocks. Nothing is sent when the
    /// blocks are over a limit or invalid.
    ///
    /// # Errors
    /// The blocks do not fit the bridge limits, or the pipe is closed.
    pub async fn send_turn_blocks(
        &mut self,
        turn_id: &str,
        content: &[ToolContent],
    ) -> Result<(), BridgeError> {
        let frames = input_frames(InputKind::Turn, turn_id, content)?;
        self.send_stream(&frames).await
    }

    /// Hands user-side text to the turn that waits for tool results.
    ///
    /// # Errors
    /// The pipe is closed.
    pub async fn queue_input(&mut self, input_id: &str, text: &str) -> Result<(), BridgeError> {
        self.queue_input_blocks(
            input_id,
            &[ToolContent::Text {
                text: text.to_owned(),
            }],
        )
        .await
    }

    /// Hands ordered text and image blocks to the turn that waits for tool results.
    /// Nothing is sent when the blocks are over a limit or invalid.
    ///
    /// # Errors
    /// The blocks do not fit the bridge limits, or the pipe is closed.
    pub async fn queue_input_blocks(
        &mut self,
        input_id: &str,
        content: &[ToolContent],
    ) -> Result<(), BridgeError> {
        let frames = input_frames(InputKind::Queue, input_id, content)?;
        self.send_stream(&frames).await
    }

    /// Answers one pending MCP call, exactly once. The host calls this only after
    /// its own approval and execution decided what the result is.
    ///
    /// # Errors
    /// `call_id` is not a pending call, or the pipe is closed.
    pub async fn reply_tool(
        &mut self,
        call_id: &str,
        content: Vec<ToolContent>,
        is_error: bool,
    ) -> Result<(), BridgeError> {
        // A retired session answers nothing, and the call stays pending: neither a success
        // nor a synthetic error reaches the old session.
        if self.stdin.is_none() {
            return Err(BridgeError::Retired);
        }
        // Before the call is taken off the pending list: a result the bridge cannot
        // carry is an error of this step, not an answered call.
        let frames = tool_result_frames(call_id, &content, is_error)?;
        if !self.pending.contains(call_id) {
            return Err(BridgeError::UnknownCall(call_id.to_owned()));
        }
        let bytes = encode_stream(&frames)?;
        // A call that was answered stays answered, whatever happens to the write: once the
        // credential check passed the call leaves the pending list before the first byte is
        // written, so a write that failed half-way is never answered a second time. A check
        // that refuses leaves it pending and writes nothing.
        self.write_gated(&bytes, Some(call_id)).await
    }

    /// Releases the tool batch the CLI rejected (`foreign_rejected`): the one frame that lets the
    /// bridge answer the CLI's hook, so that it makes its next request. Written through the
    /// credential gate like any other data a session is handed: a refusal there writes nothing.
    ///
    /// # Errors
    /// The session is retired, the credential changed, or the pipe is closed.
    pub async fn release_batch(&mut self, message_id: &str) -> Result<(), BridgeError> {
        if self.stdin.is_none() {
            return Err(BridgeError::Retired);
        }
        let bytes = encode(&HostFrame::ReleaseBatch {
            message_id: message_id.to_owned(),
        })?;
        self.write_gated(&bytes, None).await
    }

    pub fn pending_calls(&self) -> impl Iterator<Item = &str> {
        self.pending.iter().map(String::as_str)
    }

    pub const fn identity(&self) -> &BridgeIdentity {
        &self.identity
    }

    pub const fn ready(&self) -> &ReadyInfo {
        &self.ready
    }

    pub const fn timings(&self) -> StartupTimings {
        self.timings
    }

    /// The child's TMPDIR as the child names it: `/tmp` on Linux, its own real directory on
    /// macOS (ADR 0053 D3), emptied once the launch is confirmed stopped.
    pub fn child_tmp_dir(&self) -> &str {
        &self.paths.tmp_dir
    }

    /// The bridge process (the bwrap launcher is its parent) as the host sees it.
    pub fn host_pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn egress_stats(&self) -> sandbox::egress::EgressStats {
        self.relay.stats()
    }

    pub fn stderr_tail_text(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|tail| String::from_utf8_lossy(&tail).into_owned())
            .unwrap_or_default()
    }

    /// A handle that kills the whole process group from another task, for
    /// cancellation while this session is blocked in [`next_frame`](Self::next_frame).
    pub fn kill_handle(&self) -> OwnedGroup {
        self.child.group().clone()
    }

    /// Stops the bridge, its Claude Code child and every descendant, and waits
    /// until the guard has reaped them.
    ///
    /// # Errors
    /// The guard could not confirm the reap.
    pub async fn kill(&mut self) -> std::io::Result<()> {
        if self.stopped {
            return Ok(());
        }
        if let Err(error) = stop_child(&mut self.child).await {
            self.unconfirmed = true;
            return Err(error);
        }
        self.stopped = true;
        self.unconfirmed = false;
        self.clear_child_area().await;
        Ok(())
    }

    /// macOS: empties the launch's own directories once its process group is confirmed stopped
    /// (ADR 0053 D3), so that what the child wrote there (an input image below its TMPDIR, say)
    /// does not outlast the launch. Done once; a failure is logged and leaves the directories to
    /// the next launch of the session, which makes them again.
    async fn clear_child_area(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(area) = self.paths.area.take() {
            let cleared = tokio::task::spawn_blocking(move || area.clear()).await;
            if !matches!(cleared, Ok(Ok(()))) {
                tracing::warn!("could not empty a stopped Claude Agent SDK child's directories");
            }
        }
    }

    /// The tree of this session could not be confirmed gone: its count stays held, for good.
    pub(super) fn keep_counted(&mut self) {
        if let Some(permit) = self.permit.take() {
            permit.keep_counted();
        }
    }

    /// Hands the count of this session's tree to the session that replaces it. Only for a tree
    /// that is confirmed gone: the count never leaves a tree that may still run.
    pub(super) fn take_permit(&mut self) -> Option<ResidentPermit> {
        if self.retired.is_some() {
            self.permit.take()
        } else {
            None
        }
    }

    /// The tree of the old session, once [`retire`](Self::retire) confirmed it gone.
    pub const fn retired(&self) -> Option<&Retired> {
        self.retired.as_ref()
    }

    /// Kill-first retirement of the session (ADR 0048 b2, S1-K). Its input is closed first, so
    /// that nothing more can reach it; the process tree is taken before anything is
    /// signalled; the guard's process group is killed; and the tree is looked at again until
    /// no member of it runs. A pending MCP call is neither answered nor failed.
    ///
    /// Only `Ok` is a confirmation. The leader's wait, the ledger's reap count and a search
    /// by name are each insufficient alone, and an unobservable tree or a deadline with
    /// members still running is an error: the old session is then possibly alive, and no new
    /// session may be started on the strength of it. Safe to call again, also after the
    /// future was dropped part-way: what was captured is kept and extended.
    ///
    /// # Errors
    /// See [`RetireError`].
    pub async fn retire(&mut self) -> Result<Retired, RetireError> {
        self.retire_with(&HostProc, RETIRE_DEADLINE).await
    }

    /// Takes the tree (or extends what was taken) without signalling anything: the first half
    /// of [`retire_with`](Self::retire_with). A failed look is remembered, and the retirement
    /// then reports the tree as unknown.
    fn take_tree(&mut self, source: &dyn ProcSource) {
        if self.tree_unknown.is_some() {
            return;
        }
        if let Err(error) = self.look_at_tree(source) {
            self.tree_unknown = Some(error);
        }
    }

    fn look_at_tree(&mut self, source: &dyn ProcSource) -> Result<(), String> {
        match (&mut self.watch, &self.root) {
            (Some(watch), _) => watch.observe(source).map(drop),
            (None, Ok(root)) => TreeWatch::take(source, *root).map(|watch| {
                self.watch = Some(watch);
            }),
            (None, Err(error)) => Err(error.clone()),
        }
    }

    /// The tree as a boundary record needs it before anything is signalled: the bridge's own
    /// process (on macOS its launcher, the leader of its process group), the init of its PID
    /// namespace (Linux; macOS has none) and every member seen. Unlike the retirement's look, a
    /// failed one is not remembered: nothing was stopped, so the next preparation looks again.
    ///
    /// # Errors
    /// The tree could not be observed, or on Linux no init was pinned: the record would prove
    /// nothing.
    pub fn observe_tree(
        &mut self,
        source: &dyn ProcSource,
    ) -> Result<(ProcId, Option<ProcId>, Vec<ProcId>), String> {
        if let Some(error) = &self.tree_unknown {
            return Err(error.clone());
        }
        self.look_at_tree(source)?;
        let (root, init, members) = self
            .tree_taken()
            .ok_or_else(|| "no tree was taken".to_owned())?;
        if init.is_none() && !cfg!(target_os = "macos") {
            return Err("the bridge's namespace init was not pinned".to_owned());
        }
        Ok((root, init, members))
    }

    /// What of the tree has been taken so far: the bridge's own process, the init of its PID
    /// namespace (once pinned) and every member seen. `None` when no tree could be taken.
    pub fn tree_taken(&self) -> Option<(ProcId, Option<ProcId>, Vec<ProcId>)> {
        self.watch
            .as_ref()
            .map(|watch| (watch.root(), watch.init(), watch.members()))
    }

    /// [`retire`](Self::retire) with the process table and the deadline given.
    ///
    /// # Errors
    /// See [`RetireError`].
    pub async fn retire_with(
        &mut self,
        source: &dyn ProcSource,
        deadline: Duration,
    ) -> Result<Retired, RetireError> {
        if let Some(done) = &self.retired {
            return Ok(done.clone());
        }
        // The tree is taken (or extended) first: closing the input already makes the bridge
        // start to stop its children, and a tree taken after that would miss what it had
        // already ended. A tree taken once the bridge is gone cannot be traced back to it.
        self.take_tree(source);
        self.stdin = None;
        // Killed whether or not the tree could be observed: not knowing is no reason to
        // leave the session running.
        if !self.stopped {
            if let Err(error) = stop_child(&mut self.child).await {
                self.unconfirmed = true;
                return Err(RetireError::Kill(error));
            }
            self.stopped = true;
            self.unconfirmed = false;
        }
        self.clear_child_area().await;
        if let Some(error) = &self.tree_unknown {
            return Err(RetireError::Unobservable(error.clone()));
        }
        let Some(watch) = self.watch.as_mut() else {
            return Err(RetireError::Unobservable("no tree was taken".to_owned()));
        };
        let retired = watch.wait_gone(source, deadline).await?;
        self.retired = Some(retired.clone());
        Ok(retired)
    }

    /// Asks the bridge to stop, then makes sure nothing is left.
    ///
    /// # Errors
    /// The guard could not confirm the reap.
    pub async fn shutdown(mut self) -> std::io::Result<()> {
        if self.send(&HostFrame::Shutdown).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Ok(Some(frame)) = self.reader.read().await {
                    if frame == BridgeFrame::Bye {
                        break;
                    }
                }
            })
            .await;
        }
        self.kill().await
    }
}

/// Kills the bridge's process group and reaps it. On macOS the group is first confirmed to
/// hold nothing but its exited launcher (ADR 0053 D4), within [`RETIRE_DEADLINE`]; on Linux
/// the guard's own reap stands, and the PID namespace's end is what the retirement confirms.
async fn stop_child(child: &mut OwnedChild) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(target_os = "macos")]
    {
        child.kill_and_confirm_group(RETIRE_DEADLINE).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        child.kill_and_wait().await
    }
}

/// What ties a live session to the credential its account was shown for.
struct CredentialGuard {
    store: Arc<PreparedStore>,
    generation: Generation,
    /// Set by the first refusal: nothing is written to this session again.
    refused: bool,
    /// What a second launch over the same store is made from when the credential changed;
    /// `None` for a launch that stops on a refresh instead (the measurement of stage 2).
    again: Option<Box<BridgeConfig>>,
}

impl Drop for BridgeSession {
    fn drop(&mut self) {
        self.stderr_task.abort();
        // The tree's count goes back with the session, unless nobody confirmed the tree stopped.
        if self.unconfirmed
            && let Some(permit) = self.permit.take()
        {
            permit.keep_counted();
        }
    }
}

/// The bridge's command under the launch's sandbox, and what its frames name the child's paths.
#[cfg(not(target_os = "macos"))]
async fn sandboxed_command(
    config: &BridgeConfig,
    config_dir: &std::path::Path,
    relay: &EgressRelay,
    store: Option<&PreparedStore>,
) -> Result<(sandbox::owned::OwnedCommand, ChildPaths), BridgeError> {
    use sandbox::inference::InferenceSandbox;

    let bundle = &config.bundle;
    let detect_ledger = config.ledger.clone();
    let bwrap_program = config.bwrap_program.clone();
    let socket = relay
        .socket_path()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| {
            BridgeError::Spawn(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "the Claude Agent SDK child on Linux needs the relay's Unix socket",
            ))
        })?;
    let (runtime_ro, loader, cfg_dir) = (
        bundle.ro_paths().to_vec(),
        bundle.loader().map(std::path::Path::to_path_buf),
        config_dir.to_path_buf(),
    );
    let mut sandbox = tokio::task::spawn_blocking(move || match bwrap_program {
        Some(program) => InferenceSandbox::detect_with_program(
            &program,
            runtime_ro,
            loader,
            cfg_dir,
            socket,
            Some(&detect_ledger),
        ),
        None => InferenceSandbox::detect(runtime_ro, loader, cfg_dir, socket, Some(&detect_ledger)),
    })
    .await
    .map_err(|error| BridgeError::Spawn(std::io::Error::other(error)))??;
    let paths = ChildPaths::remapped();
    if let Some(ca) = config.launch.ca_file() {
        sandbox = sandbox.with_ro_file(ca.to_path_buf(), PathBuf::from(&paths.ca_file))?;
    }
    if let Some(store) = store {
        sandbox = sandbox.with_auth_dir(store.path().to_path_buf())?;
    }
    let command = sandbox.command(
        bundle.node(),
        &[bundle.entry().to_string_lossy().into_owned()],
        &config.launch.child_env_at(&paths),
    );
    Ok((command, paths))
}

/// The bridge's command under the launch's Seatbelt profile (ADR 0053 D3), and the real paths
/// its frames name. The child may write its fresh directories, the run's config directory and
/// the store's contents, execute Node, the CLI and the `security` stand-in, and connect to the
/// relay's loopback port; a sign-in may also listen on loopback for the CLI's callback.
#[cfg(target_os = "macos")]
async fn sandboxed_command(
    config: &BridgeConfig,
    config_dir: &std::path::Path,
    relay: &EgressRelay,
    store: Option<&PreparedStore>,
) -> Result<(sandbox::owned::OwnedCommand, ChildPaths), BridgeError> {
    let bundle = &config.bundle;
    let missing = |what: &str| {
        BridgeError::Spawn(std::io::Error::other(format!(
            "a macOS launch needs {what}"
        )))
    };
    let proxy_port = relay
        .loopback_port()
        .ok_or_else(|| missing("a loopback relay"))?;
    let standin = bundle
        .security_standin()
        .ok_or_else(|| missing("a bundle with the security stand-in"))?;
    let dirs = child_area_of(config).map_err(BridgeError::Spawn)?;
    let real = |path: &std::path::Path| path.canonicalize().map_err(BridgeError::Spawn);
    let config_dir = real(config_dir)?;
    let auth_dir = store.map(|store| real(store.path())).transpose()?;
    let ca_file = config.launch.ca_file().map(real).transpose()?;
    let text = |path: &std::path::Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| missing(&format!("UTF-8 paths, not {}", path.display())))
    };
    let paths = ChildPaths {
        cwd: text(&dirs.work)?,
        config_dir: text(&config_dir)?,
        home: text(&dirs.home)?,
        tmp_dir: text(&dirs.tmp)?,
        auth_dir: auth_dir
            .as_deref()
            .map(text)
            .transpose()?
            .unwrap_or_default(),
        ca_file: ca_file
            .as_deref()
            .map(text)
            .transpose()?
            .unwrap_or_default(),
        area: Some(dirs.clone()),
    };
    let boundary = sandbox::seatbelt::AgentSdkBoundary {
        executables: [bundle.node(), bundle.cli(), standin]
            .into_iter()
            .map(real)
            .collect::<Result<_, _>>()?,
        runtime: bundle
            .ro_paths()
            .iter()
            .map(|path| real(path))
            .collect::<Result<_, _>>()?,
        read_files: ca_file.into_iter().chain([dirs.work.clone()]).collect(),
        writable: vec![dirs.home.clone(), dirs.tmp.clone(), config_dir],
        store: auth_dir,
        proxy_port,
        loopback_listener: config.login,
    };
    let ledger = config.ledger.clone();
    let sandbox = tokio::task::spawn_blocking(move || {
        sandbox::seatbelt::AgentSdkSandbox::detect(&boundary, Some(&ledger))
    })
    .await
    .map_err(|error| BridgeError::Spawn(std::io::Error::other(error)))??;
    let command = sandbox.command(
        bundle.node(),
        &[bundle.entry().to_string_lossy().into_owned()],
        &config.launch.child_env_at(&paths),
        &dirs.work,
    )?;
    Ok((command, paths))
}

/// The `boundary` frame of a macOS launch and the probes it names (ADR 0053 D3), bound in a
/// private directory of the run area that the boundary does not open. `None` elsewhere.
fn launch_boundary(
    config: &BridgeConfig,
    relay: &EgressRelay,
) -> Result<Option<(super::protocol::BoundaryFrame, probes::BoundaryProbes)>, BridgeError> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let missing = |what: &str| {
        BridgeError::Spawn(std::io::Error::other(format!(
            "a macOS launch needs {what}"
        )))
    };
    let proxy_port = relay
        .loopback_port()
        .ok_or_else(|| missing("a loopback relay"))?;
    let standin = config
        .bundle
        .security_standin()
        .ok_or_else(|| missing("a bundle with the security stand-in"))?;
    // The relay needs no socket on macOS, so a launch whose run area is too long for a socket
    // path (a sign-in's login and check, below the config directory) gives the probe the name
    // it has in its short area of its own (`relay_area`). Any other launch makes it below its run
    // area ([`probe_socket_of`]).
    let unix_probe = match &config.relay_socket {
        Some(socket) => socket.clone(),
        None => {
            let socket = probe_socket_of(&config.work_dir);
            if let Some(dir) = socket.parent() {
                create_private_dir(dir).map_err(BridgeError::Spawn)?;
            }
            socket
        }
    };
    let probes = probes::BoundaryProbes::bind(&unix_probe).map_err(BridgeError::Spawn)?;
    Ok(Some((probes.frame(proxy_port, standin), probes)))
}

/// What is noted for the run about the retirement of a launch that ended before it was a session.
/// The check of a changed credential notes a fixed kind only: the retirement's error can hold
/// the lines of `/proc`, and the note reaches the caller that ends the run.
fn retirement_record(error: &RetireError, reverify: bool) -> String {
    if reverify {
        NotRetired::of(error).to_string()
    } else {
        error.to_string()
    }
}

/// What of the check is certain, and what is not: the refusal (or success) the check ended with, and
/// whether its tree was not confirmed gone. A tree that is not confirmed gone makes the check
/// unverifiable, whatever the check itself found (this is the one place that orders them).
fn judge_check(
    ended: Result<Result<(), AuthRefusal>, BridgeError>,
) -> (Result<(), AuthRefusal>, Option<NotRetired>) {
    let unverifiable = || Err(AuthRefusal::CredentialGenerationUnverifiable);
    match ended {
        Ok(outcome) => (outcome, None),
        Err(BridgeError::CheckNotRetired { why, .. }) => (unverifiable(), Some(why)),
        Err(BridgeError::FirstAttemptNotGone(error)) => {
            (unverifiable(), Some(NotRetired::of(&error)))
        }
        Err(BridgeError::Spawn(error)) if sandbox::owned::launch_cleanup_unconfirmed(&error) => {
            (unverifiable(), Some(NotRetired::SpawnCleanup))
        }
        Err(BridgeError::Auth(refusal)) => (Err(refusal), None),
        Err(_) => (unverifiable(), None),
    }
}

/// The end of the check of a changed credential: the area is removed once the tree is confirmed
/// gone, and left (with a warning and a note) when it is not. A refusal carries the notes; a check
/// that passed stays passed (its notes were warned about already).
fn conclude(
    area: &std::path::Path,
    profile: Option<&std::path::Path>,
    ended: Result<Result<(), AuthRefusal>, BridgeError>,
    mut notes: Vec<String>,
) -> Result<(), BridgeError> {
    let (outcome, not_retired) = judge_check(ended);
    if let Some(why) = not_retired {
        tracing::warn!(
            profile = %shown(profile),
            area = %area.display(),
            reason = %why,
            "the process tree of a credential check was not confirmed gone: the check leaves its area"
        );
        notes.push(format!(
            "the check's process tree was not confirmed gone ({why}); the check did not remove its area {}",
            area.display()
        ));
    } else {
        notes.extend(remove_check_area(area, profile));
    }
    outcome.map_err(|refusal| check_refusal(refusal, notes))
}

/// Removes the area of a check. A failure is a warning (profile, area, the OS error) and a note
/// for the refusal; an area that is not there is not one. The OS error holds no path or content.
fn remove_check_area(area: &std::path::Path, profile: Option<&std::path::Path>) -> Option<String> {
    match std::fs::remove_dir_all(area) {
        Ok(()) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(
                profile = %shown(profile),
                area = %area.display(),
                %error,
                "the area of a credential check could not be removed"
            );
            Some(format!(
                "the check's area {} could not be removed: {error}",
                area.display()
            ))
        }
    }
}

/// The refusal of a check: exactly the typed refusal when nothing was left behind, and one that
/// starts with the same text, followed by what was left, when something was.
fn check_refusal(refusal: AuthRefusal, notes: Vec<String>) -> BridgeError {
    if notes.is_empty() {
        BridgeError::Auth(refusal)
    } else {
        BridgeError::LeftBehind {
            error: Box::new(refusal.into()),
            left: notes.join("; "),
        }
    }
}

fn shown(profile: Option<&std::path::Path>) -> String {
    profile.map_or_else(String::new, |dir| dir.display().to_string())
}

pub(super) fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// A bundle built for another frame protocol is refused at the handshake, before the
/// `start` frame: nothing is sent upstream, and no setting it would have ignored is
/// silently dropped. There is no compatibility layer.
fn check_protocol(protocol: u32) -> Result<(), BridgeError> {
    if protocol == PROTOCOL_VERSION {
        return Ok(());
    }
    Err(BridgeError::Startup(format!(
        "the bridge bundle speaks protocol {protocol} but this core speaks protocol \
         {PROTOCOL_VERSION}: it was built from an older or newer evorch. Rebuild it with \
         `nix build .#claude-agent-sdk-bridge` and set the bundle path of the provider profile \
         (`sdk_live.bundle`, `backend.live.bundle` or `backend.offline_mock.bundle`) to the new \
         output path"
    )))
}

/// Refuses a `ready` whose effective MCP servers are not exactly one connected
/// `evorch` serving exactly the catalog the host presented.
fn verify_effective_catalog(
    catalog: &[CatalogTool],
    servers: &[McpServerStatus],
) -> Result<(), BridgeError> {
    let mismatch = |detail: String| Err(BridgeError::CatalogMismatch(detail));
    let [server] = servers else {
        return mismatch(format!("{} MCP servers, expected exactly 1", servers.len()));
    };
    if server.name != "evorch" {
        return mismatch(format!("unexpected MCP server {:?}", server.name));
    }
    if server.status != "connected" {
        return mismatch(format!("evorch is {:?}, not connected", server.status));
    }
    let expected: BTreeSet<&str> = catalog.iter().map(|tool| tool.name.as_str()).collect();
    let offered: BTreeSet<&str> = server.tools.iter().map(String::as_str).collect();
    if expected.is_empty() || expected != offered || offered.len() != server.tools.len() {
        return mismatch(format!(
            "evorch serves {:?}, the host presented {:?}",
            server.tools, expected
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_of_another_protocol_is_refused_with_how_to_rebuild_it() {
        assert!(check_protocol(PROTOCOL_VERSION).is_ok());
        for other in [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            let error = check_protocol(other).unwrap_err().to_string();
            assert!(
                error.contains(&format!("protocol {other}"))
                    && error.contains(&format!("protocol {PROTOCOL_VERSION}"))
                    && error.contains("nix build .#claude-agent-sdk-bridge")
                    && error.contains("offline_mock.bundle"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_start_is_accounted_for_only_when_every_entered_attempt_is_gone() {
        let last = Some((
            ProcId {
                pid: 400,
                start: 40,
            },
            None,
            Vec::new(),
        ));
        for (entered, gone, expected) in [
            (0, 0, stop::StartEnd::NothingSpawned),
            (1, 1, stop::StartEnd::Gone(last.clone())),
            (2, 2, stop::StartEnd::Gone(last.clone())),
            (1, 0, stop::StartEnd::Unknown),
            (2, 1, stop::StartEnd::Unknown),
        ] {
            let trace = StartTrace {
                entered,
                gone,
                last: last.clone(),
                ..StartTrace::default()
            };
            assert_eq!(trace.end(), expected, "({entered}, {gone})");
        }
    }

    #[test]
    fn the_mcp_timeout_default_is_the_clis_own_value_written_out() {
        assert_eq!(DEFAULT_MCP_TIMEOUT_MS, 100_000_000);
    }

    fn tool(name: &str) -> CatalogTool {
        CatalogTool {
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    fn server(name: &str, status: &str, tools: &[&str]) -> McpServerStatus {
        McpServerStatus {
            name: name.to_owned(),
            status: status.to_owned(),
            tools: tools.iter().map(|t| (*t).to_owned()).collect(),
        }
    }

    #[test]
    fn a_ready_with_the_expected_single_connected_server_is_accepted() {
        let catalog = [tool("read_file"), tool("write_file")];
        let servers = [server("evorch", "connected", &["write_file", "read_file"])];
        assert!(verify_effective_catalog(&catalog, &servers).is_ok());
    }

    #[test]
    fn an_empty_unconnected_or_unexpected_effective_catalog_is_refused() {
        let catalog = [tool("read_file"), tool("write_file")];
        let refused = |servers: &[McpServerStatus]| {
            matches!(
                verify_effective_catalog(&catalog, servers),
                Err(BridgeError::CatalogMismatch(_))
            )
        };
        assert!(refused(&[]), "no server");
        assert!(refused(&[server("evorch", "connected", &[])]), "no tool");
        assert!(refused(&[server(
            "evorch",
            "pending",
            &["read_file", "write_file"]
        )]));
        assert!(refused(&[server(
            "evorch",
            "failed",
            &["read_file", "write_file"]
        )]));
        assert!(refused(&[server(
            "other",
            "connected",
            &["read_file", "write_file"]
        )]));
        assert!(
            refused(&[server("evorch", "connected", &["read_file"])]),
            "missing tool"
        );
        assert!(
            refused(&[server(
                "evorch",
                "connected",
                &["read_file", "write_file", "shell"]
            )]),
            "extra tool"
        );
        assert!(
            refused(&[server("evorch", "connected", &["read_file", "read_file"])]),
            "duplicate instead of the second tool"
        );
        assert!(
            refused(&[
                server("evorch", "connected", &["read_file", "write_file"]),
                server("extra", "connected", &["x"]),
            ]),
            "an external server besides evorch"
        );
        assert!(
            matches!(
                verify_effective_catalog(&[], &[server("evorch", "connected", &[])]),
                Err(BridgeError::CatalogMismatch(_))
            ),
            "an empty host catalog is not a valid session either"
        );
    }

    #[test]
    fn only_a_loopback_upstream_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, "pem").unwrap();
        assert!(LoopbackUpstream::new("127.0.0.1:1".parse().unwrap(), ca.clone()).is_ok());
        assert!(LoopbackUpstream::new("[::1]:1".parse().unwrap(), ca.clone()).is_ok());
        for remote in ["160.79.104.10:443", "10.0.0.1:443", "0.0.0.0:443"] {
            assert!(
                matches!(
                    LoopbackUpstream::new(remote.parse().unwrap(), ca.clone()),
                    Err(BridgeError::UpstreamNotLoopback(_))
                ),
                "{remote}"
            );
        }
        assert!(matches!(
            LoopbackUpstream::new("127.0.0.1:1".parse().unwrap(), dir.path().join("none.pem")),
            Err(BridgeError::UpstreamCaMissing(_))
        ));
    }

    // Given: a run area whose own relay socket path is the longest a unix socket can bind
    //        (107 bytes), made with the paths a launch builds
    // When: the socket of the check of a changed credential is bound below that area
    // Then: it binds too, and its path is the shorter
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn the_relay_socket_of_a_check_binds_wherever_the_sessions_own_does() {
        use std::os::unix::net::UnixListener;
        let base = tempfile::Builder::new()
            .prefix("s")
            .tempdir_in("/tmp")
            .unwrap();
        let own = |area: &std::path::Path, check: bool| relay_dir_of(area, check).join("e.sock");
        let probe = own(base.path(), false);
        let padding = 107 - probe.as_os_str().len() - 1;
        let work_dir = base.path().join("w".repeat(padding));
        let session = own(&work_dir, false);
        let check = own(&reverify_area(&work_dir), true);
        assert_eq!(session.as_os_str().len(), 107);
        assert!(check.as_os_str().len() < session.as_os_str().len());
        for socket in [&session, &check] {
            std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
            UnixListener::bind(socket).unwrap_or_else(|e| panic!("{}: {e}", socket.display()));
        }
    }

    // Given: the longest run area whose Linux relay socket still binds (107 bytes)
    // When: the macOS probe sockets of the session and of the check of a changed credential
    //       (below `v`) are named for that area
    // Then: both fit Darwin's 104 bytes, and on macOS both bind
    #[test]
    fn the_macos_probe_sockets_fit_wherever_the_linux_relay_socket_does() {
        let base = tempfile::Builder::new()
            .prefix("s")
            .tempdir_in("/tmp")
            .unwrap();
        let linux = |area: &std::path::Path| relay_dir_of(area, false).join("e.sock");
        let padding = 107 - linux(base.path()).as_os_str().len() - 1;
        let work_dir = base.path().join("w".repeat(padding));
        assert_eq!(linux(&work_dir).as_os_str().len(), 107);

        let session = probe_socket_of(&work_dir);
        let check = probe_socket_of(&reverify_area(&work_dir));

        for socket in [&session, &check] {
            assert!(socket.as_os_str().len() <= 104, "{}", socket.display());
            if cfg!(target_os = "macos") {
                std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
                std::os::unix::net::UnixListener::bind(socket)
                    .unwrap_or_else(|e| panic!("{}: {e}", socket.display()));
            }
        }
    }

    // ---- what the check of a changed credential leaves behind (#1888) ---------------------

    use std::collections::BTreeMap;

    const MISMATCH: AuthRefusal = AuthRefusal::AccountMismatch;
    const UNVERIFIABLE: AuthRefusal = AuthRefusal::CredentialGenerationUnverifiable;

    fn typed(refusal: AuthRefusal) -> String {
        BridgeError::Auth(refusal).to_string()
    }

    fn not_retired(error: BridgeError, why: NotRetired) -> BridgeError {
        BridgeError::CheckNotRetired {
            error: Box::new(error),
            why,
        }
    }

    /// An area of a check with something in it, below a fresh directory.
    fn area_with_content(dir: &std::path::Path) -> PathBuf {
        let area = dir.join("v");
        std::fs::create_dir_all(area.join("config").join("sub")).unwrap();
        std::fs::write(area.join("config").join("sub").join("file"), b"x").unwrap();
        area
    }

    async fn join_error() -> tokio::task::JoinError {
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        task.await.unwrap_err()
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

    struct FieldValues(BTreeMap<String, String>);

    impl tracing::field::Visit for FieldValues {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = FieldValues(BTreeMap::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }

    /// Runs `work` with a recorder of the events it makes (their fields, by name).
    fn capture<T>(work: impl FnOnce() -> T) -> (T, Vec<BTreeMap<String, String>>) {
        use tracing_subscriber::layer::SubscriberExt;
        let captured = Captured::default();
        // A second dispatcher kept alive, for tracing-core's concurrent callsite registration.
        let _unscoped = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let out = tracing::subscriber::with_default(
            tracing_subscriber::registry().with(captured.clone()),
            work,
        );
        let records = captured.0.lock().unwrap().clone();
        (out, records)
    }

    // Given: an area with files and subdirectories, a path with nothing at it, and a path where
    //        a plain file is
    // When: each is removed as the area of a check
    // Then: the first is gone and says nothing; the second says nothing; the third is left and
    //       the note names it with the OS error
    #[test]
    fn the_area_of_a_check_is_removed_and_a_removal_that_fails_is_noted() {
        let dir = tempfile::tempdir().unwrap();
        let full = area_with_content(dir.path());
        assert_eq!(remove_check_area(&full, None), None);
        assert!(!full.exists());
        assert_eq!(remove_check_area(&full, None), None, "nothing to remove");
        let file = dir.path().join("w");
        std::fs::write(&file, b"in the way").unwrap();
        let note = remove_check_area(&file, None).expect("a note");
        assert!(
            note.contains(&file.display().to_string()) && note.contains("Not a directory"),
            "{note}"
        );
        assert!(file.is_file(), "the file is left");
    }

    // Given: a refusal of a check, with and without notes of what was left
    // When: the refusal of the check is made
    // Then: without notes it is exactly the typed refusal; with them it starts with the text of
    //       the typed refusal, then the notes, and is still the kind of a credential check
    #[test]
    fn a_refusal_of_a_check_is_the_typed_one_unless_something_was_left() {
        assert!(matches!(
            check_refusal(MISMATCH, Vec::new()),
            BridgeError::Auth(AuthRefusal::AccountMismatch)
        ));
        let left = check_refusal(MISMATCH, vec!["one".to_owned(), "two".to_owned()]);
        assert!(matches!(left, BridgeError::LeftBehind { .. }), "{left:?}");
        assert_eq!(left.to_string(), format!("{}; one; two", typed(MISMATCH)));
        assert_eq!(
            left.launch_failure(),
            super::super::hub::LaunchFailure::CredentialCheck
        );
    }

    // Given: a check that was refused before anything was spawned, because the run's launch record
    //        could be neither written nor removed, with no area of the check yet, and with a note
    //        of an earlier area that could not be removed
    // When: the check ends
    // Then: it is the refusal of a credential that cannot be verified, which stops the session: the
    //       typed refusal alone, or with the note of what was left
    #[test]
    fn a_check_refused_for_its_launch_record_is_the_unverifiable_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let refused = || BridgeError::Spawn(std::io::Error::other(stop::RECORD_REFUSED));
        let absent = dir.path().join("v");
        let error = conclude(&absent, None, Err(refused()), Vec::new()).unwrap_err();
        assert!(
            matches!(
                error,
                BridgeError::Auth(AuthRefusal::CredentialGenerationUnverifiable)
            ),
            "{error:?}"
        );
        let left = conclude(
            &absent,
            None,
            Err(refused()),
            vec!["an old area".to_owned()],
        )
        .unwrap_err();
        assert!(
            matches!(&left, BridgeError::LeftBehind { error, left }
                if matches!(**error, BridgeError::Auth(AuthRefusal::CredentialGenerationUnverifiable))
                    && left.contains("an old area")),
            "{left:?}"
        );
    }

    // Given: every way the launch of a check can end
    // When: it is judged
    // Then: what the check found stands, except that a tree not confirmed gone makes it
    //       unverifiable whatever it found, with the kind of the failure to confirm it
    #[tokio::test]
    async fn a_check_whose_tree_is_not_confirmed_gone_is_unverifiable_whatever_it_found() {
        let unobservable = || RetireError::Unobservable("a line of /proc".to_owned());
        let running = |count: u32| RetireError::StillRunning {
            running: (0..count).map(|pid| ProcId { pid, start: 1 }).collect(),
            waited: Duration::ZERO,
        };
        let changed = AuthRefusal::CredentialGenerationChanged;
        type Ended = Result<Result<(), AuthRefusal>, BridgeError>;
        type Judged = (Result<(), AuthRefusal>, Option<NotRetired>);
        let cases: Vec<(&str, Ended, Judged)> = vec![
            ("passed", Ok(Ok(())), (Ok(()), None)),
            ("refused", Ok(Err(changed)), (Err(changed), None)),
            (
                "refused, tree unobservable",
                Err(not_retired(
                    BridgeError::Auth(MISMATCH),
                    NotRetired::of(&unobservable()),
                )),
                (Err(UNVERIFIABLE), Some(NotRetired::Unobservable)),
            ),
            (
                "failed, processes still running",
                Err(not_retired(
                    BridgeError::Startup("x".to_owned()),
                    NotRetired::of(&running(2)),
                )),
                (Err(UNVERIFIABLE), Some(NotRetired::StillRunning(2))),
            ),
            (
                "first attempt not gone",
                Err(BridgeError::FirstAttemptNotGone(unobservable())),
                (Err(UNVERIFIABLE), Some(NotRetired::Unobservable)),
            ),
            (
                "spawn cleanup not confirmed",
                Err(BridgeError::Spawn(std::io::Error::other(
                    join_error().await,
                ))),
                (Err(UNVERIFIABLE), Some(NotRetired::SpawnCleanup)),
            ),
            (
                "spawn failed",
                Err(BridgeError::Spawn(std::io::Error::other("plain"))),
                (Err(UNVERIFIABLE), None),
            ),
            (
                "typed refusal",
                Err(BridgeError::Auth(MISMATCH)),
                (Err(MISMATCH), None),
            ),
            (
                "another failure",
                Err(BridgeError::Startup("x".to_owned())),
                (Err(UNVERIFIABLE), None),
            ),
        ];
        for (what, ended, expected) in cases {
            assert_eq!(judge_check(ended), expected, "{what}");
        }
    }

    // Given: the end of a check in each combination of what it found, whether its tree is
    //        confirmed gone, and whether its area can be removed
    // When: it is concluded
    // Then: the area is removed only for a confirmed tree; a refusal is exactly typed when
    //       nothing is left and carries what was left otherwise; a check that passed stays passed
    #[tokio::test]
    async fn the_area_of_a_check_is_removed_only_once_its_tree_is_confirmed_gone() {
        let profile = std::path::Path::new("/profile");
        let dir = tempfile::tempdir().unwrap();
        let in_the_way = |area: &std::path::Path| std::fs::write(area, b"in the way").unwrap();

        // a: confirmed, removable, refused
        let area = area_with_content(dir.path());
        let outcome = conclude(&area, Some(profile), Ok(Err(MISMATCH)), Vec::new());
        assert!(
            matches!(outcome, Err(BridgeError::Auth(MISMATCH))),
            "{outcome:?}"
        );
        assert!(!area.exists());

        // b: confirmed, the area cannot be removed
        in_the_way(&area);
        let text = conclude(&area, Some(profile), Ok(Err(MISMATCH)), Vec::new())
            .unwrap_err()
            .to_string();
        assert!(
            text.starts_with(&format!("{}; ", typed(MISMATCH))),
            "{text}"
        );
        assert!(text.contains(&area.display().to_string()), "{text}");
        std::fs::remove_file(&area).unwrap();

        // c: not confirmed, with the refusal the check had: unverifiable, the area stays
        let area = area_with_content(dir.path());
        let ended = Err(not_retired(
            BridgeError::Auth(MISMATCH),
            NotRetired::Unobservable,
        ));
        let error = conclude(&area, Some(profile), ended, Vec::new()).unwrap_err();
        assert!(
            matches!(&error, BridgeError::LeftBehind { error, .. }
                if matches!(**error, BridgeError::Auth(AuthRefusal::CredentialGenerationUnverifiable))),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(
            text.starts_with(&format!("{}; ", typed(UNVERIFIABLE))),
            "{text}"
        );
        assert!(
            text.contains(&NotRetired::Unobservable.to_string()),
            "{text}"
        );
        assert!(text.contains(&area.display().to_string()), "{text}");
        assert!(
            area.join("config").join("sub").join("file").is_file(),
            "the area and what is in it stay"
        );

        // d: the cleanup of a failed spawn not confirmed: the same, with its own reason
        let ended = Err(BridgeError::Spawn(std::io::Error::other(
            join_error().await,
        )));
        let text = conclude(&area, Some(profile), ended, Vec::new())
            .unwrap_err()
            .to_string();
        assert!(
            text.contains(&NotRetired::SpawnCleanup.to_string()),
            "{text}"
        );
        assert!(area.join("config").is_dir(), "the area stays");
        std::fs::remove_dir_all(&area).unwrap();

        // e: confirmed, passed, the area cannot be removed: still passed, one warning
        in_the_way(&area);
        let (outcome, records) = capture(|| conclude(&area, Some(profile), Ok(Ok(())), Vec::new()));
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(records.len(), 1, "{records:?}");
        assert!(
            records[0]["message"].contains("could not be removed")
                && records[0]["area"].contains(&area.display().to_string())
                && records[0]["profile"].contains("/profile"),
            "{records:?}"
        );
        std::fs::remove_file(&area).unwrap();

        // f: the area before the launch was not removed either: both are said
        in_the_way(&area);
        let before = remove_check_area(&area, Some(profile)).expect("a note");
        let text = conclude(
            &area,
            Some(profile),
            Ok(Err(MISMATCH)),
            vec![before.clone()],
        )
        .unwrap_err()
        .to_string();
        assert!(text.starts_with(&typed(MISMATCH)), "{text}");
        assert_eq!(text.matches("could not be removed").count(), 2, "{text}");
        assert!(text.contains(&before), "{text}");
    }

    // Given: reasons a tree is not confirmed gone that carry what must never leave the check:
    //        the line of `/proc` with a command name, an OS error with it, and the PIDs and
    //        start times of the processes that still run
    // When: the check is concluded with each, and the retirement of a check is recorded
    // Then: the refusal, every field of every event, and the record for the run have none of it
    //       (only the kind, and how many processes ran); a record of any other launch is the
    //       text of the error as before
    #[tokio::test]
    async fn the_reason_a_check_is_not_confirmed_gone_never_carries_what_a_process_table_held() {
        const SECRET: &str = "7 (SECRET-cmd) S 1 2 3";
        let profile = std::path::Path::new("/profile");
        let errors = [
            RetireError::Unobservable(SECRET.to_owned()),
            RetireError::Kill(std::io::Error::other(SECRET)),
            RetireError::StillRunning {
                running: vec![ProcId {
                    pid: 4242,
                    start: 777,
                }],
                waited: Duration::from_secs(1),
            },
        ];
        let dir = tempfile::tempdir().unwrap();
        for error in &errors {
            let why = NotRetired::of(error);
            let area = area_with_content(dir.path());
            let ended = Err(not_retired(BridgeError::Auth(MISMATCH), why));
            let (outcome, records) = capture(|| conclude(&area, Some(profile), ended, Vec::new()));
            // The random name of the directory is not what is looked for.
            let hide = |text: String| text.replace(&area.display().to_string(), "<area>");
            let shown = [
                hide(outcome.unwrap_err().to_string()),
                hide(format!("{records:?}")),
                why.to_string(),
                retirement_record(error, true),
            ];
            assert_eq!(retirement_record(error, true), why.to_string());
            assert_eq!(retirement_record(error, false), error.to_string());
            for text in &shown {
                for secret in [SECRET, "SECRET", "4242", "777"] {
                    assert!(!text.contains(secret), "{secret} in {text}");
                }
            }
            if matches!(why, NotRetired::StillRunning(_)) {
                assert!(shown[0].contains("1 of its processes"), "{}", shown[0]);
            }
            assert_eq!(records.len(), 1, "{records:?}");
            std::fs::remove_dir_all(&area).unwrap();
        }
    }
}
