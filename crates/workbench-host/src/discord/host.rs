//! The live Discord connection of a core (ADR 0047 §1, §2, §3; D-04, D-08, D-09).
//!
//! [`DiscordHost`] is what binds the pieces to one running core: it judges the owner's
//! bindings afresh at every use, keeps one adapter and one reply service per binding that
//! resolves, walks the channel's history on a tick and hands the pages to the runtime's
//! notice commit, and answers the two intake tools. It starts nothing by itself: the
//! bootstrap spawns [`DiscordHost::run`] once recovery has finished.
//!
//! - **Fresh judgement.** Every question about a binding re-reads the owner's user-only
//!   configuration, records it in the epoch ledger and resolves it against the registered
//!   projects and the stored intake thread. A ledger that cannot be saved authorizes
//!   nothing: no stale snapshot is used while an observation failed.
//! - **One adapter per binding.** Each binding has its own HTTP client and so its own
//!   rate-limit state. Discord's global limit is per bot, but one binding polls a channel
//!   every half minute and sends a handful of messages: two bindings that share a bot are
//!   expected to be rare, and sharing the limit state between them is left to the caller
//!   that would wire one adapter to several bindings.
//! - **No connection without a verified bot.** A binding is served only after the adapter's
//!   `verify` succeeded; `401` and an identity mismatch stop replies in the ledger.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use config::{ConnectionGeneration, DiscordBinding, DiscordConfig, DiscordEpochs, DiscordId};
use runtime::discord_delivery::ScannedMessage;
use runtime::discord_tools::{DiscordCaller, DiscordToolAnswer, DiscordToolSink};
use runtime::{AgentRuntime, WeakAgentRuntime};
use sandbox::approval::ApprovalRegistry;
use serde_json::json;
use storage::StorageHandle;
use storage::discord_notice::DiscordPageProgress;
use storage::discord_reply::DiscordReplyPause;
use tokio::sync::Notify;
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::ids::{ClientId, ProjectId};
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordObservationFailure, DiscordProblem, ProjectDiscordStatus,
};
use workspace_state::SidebarStore;

use super::adapter::{Baseline, DiscordAdapter, HistoryScan, MemberRoles, VerifyError};
use super::credential::{CredentialFailure, open_keyring, resolve_token};
use super::read::{self, Floor};
use super::refs::IssuedRefs;
use super::reply::{Clock, CurrentBinding, ReplyCall, ReplyService};
use super::rest::RestError;
use super::status::{
    Composed, Facts, ObservationBook, StatusHub, StatusSource, problem_of_credential,
    problem_of_rest, problem_of_verify,
};
use crate::discord_binding::{ResolvedBinding, resolve_all};
use crate::discord_epoch_store::DiscordEpochStore;

/// Seconds between two looks at the channel.
pub const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// History pages read per tick; the rest of a long gap is read on the next ticks.
const PAGES_PER_TICK: usize = 5;
/// Members looked up per tick while judging a page.
const MEMBER_LOOKUPS_PER_TICK: usize = 50;
/// Minimum gap between two tries to bring a binding's connection up.
const CONNECT_RETRY_MS: i64 = 60_000;

/// Why a connection could not be made. Kinds only, never a secret or a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    Credential(CredentialFailure),
    Transport,
}

/// A digest of the credential an adapter was made with: it says whether the credential that is
/// stored now is that one, and holds nothing from which the token could be rebuilt.
pub type CredentialDigest = [u8; 32];

/// An adapter and the credential it was made with.
pub struct Connected {
    pub adapter: DiscordAdapter,
    pub credential: CredentialDigest,
}

/// Makes the adapter of a binding. Production reads the keyring and talks to Discord; a test
/// build supplies one that talks to a mock on the loopback interface.
#[async_trait::async_trait]
pub trait Connector: Send + Sync + 'static {
    async fn connect(&self, binding: &DiscordBinding) -> Result<Connected, ConnectFailure>;

    /// The credential stored now. A connection is used only while this is the one it was made
    /// with: a removed, locked or replaced entry ends it.
    async fn credential(
        &self,
        binding: &DiscordBinding,
    ) -> Result<CredentialDigest, ConnectFailure>;
}

pub(super) fn digest_of(token: &super::credential::BotToken) -> CredentialDigest {
    use sha2::Digest;
    sha2::Sha256::digest(token.expose().as_bytes()).into()
}

/// The only production connector: the OS keyring and `https://discord.com`.
pub struct KeyringConnector;

impl KeyringConnector {
    async fn token(
        binding: &DiscordBinding,
    ) -> Result<super::credential::BotToken, ConnectFailure> {
        let store = open_keyring().await.map_err(ConnectFailure::Credential)?;
        resolve_token(store, &binding.credential)
            .await
            .map_err(ConnectFailure::Credential)
    }
}

/// The production guard: the keyring entry of the binding, read afresh for each request, must
/// hold the token the transport was made with.
struct KeyringGuard {
    binding: DiscordBinding,
    credential: CredentialDigest,
}

#[async_trait::async_trait]
impl super::rest::CredentialGuard for KeyringGuard {
    async fn holds(&self) -> bool {
        KeyringConnector::token(&self.binding)
            .await
            .is_ok_and(|token| digest_of(&token) == self.credential)
    }
}

#[async_trait::async_trait]
impl Connector for KeyringConnector {
    async fn connect(&self, binding: &DiscordBinding) -> Result<Connected, ConnectFailure> {
        let token = Self::token(binding).await?;
        let credential = digest_of(&token);
        let guard = Arc::new(KeyringGuard {
            binding: binding.clone(),
            credential,
        });
        let adapter = DiscordAdapter::connect(binding, token, guard)
            .map_err(|_| ConnectFailure::Transport)?;
        Ok(Connected {
            adapter,
            credential,
        })
    }

    async fn credential(
        &self,
        binding: &DiscordBinding,
    ) -> Result<CredentialDigest, ConnectFailure> {
        Ok(digest_of(&Self::token(binding).await?))
    }
}

/// Where the connection began, kept beside the epoch ledger: messages at or before it are
/// not shown by `discord_read`. Without an entry for the current generation nothing is read.
pub struct FloorStore {
    path: PathBuf,
    floors: Mutex<BTreeMap<String, String>>,
}

impl FloorStore {
    fn open(path: PathBuf) -> Self {
        let floors = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            floors: Mutex::new(floors),
        }
    }

    fn key(channel: &DiscordId, generation: ConnectionGeneration) -> String {
        format!("{channel}:{}", generation.get())
    }

    pub fn get(&self, channel: &DiscordId, generation: ConnectionGeneration) -> Option<Floor> {
        let floors = self
            .floors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let value = floors.get(&Self::key(channel, generation))?;
        if value == "empty" {
            return Some(Floor::Empty);
        }
        DiscordId::try_from(value.as_str()).ok().map(Floor::At)
    }

    /// Record the floor of a new connection and forget the floors of the channel's older
    /// connections. Saved before the baseline is committed, so a committed baseline always
    /// has its floor.
    fn set(
        &self,
        channel: &DiscordId,
        generation: ConnectionGeneration,
        floor: &Floor,
    ) -> std::io::Result<()> {
        let mut floors = self
            .floors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = floors.clone();
        let prefix = format!("{channel}:");
        next.retain(|key, _| !key.starts_with(&prefix));
        next.insert(
            Self::key(channel, generation),
            match floor {
                Floor::Empty => "empty".to_owned(),
                Floor::At(id) => id.as_str().to_owned(),
            },
        );
        let bytes = serde_json::to_vec(&next).map_err(std::io::Error::other)?;
        let staged = self.path.with_extension("tmp");
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&staged, bytes)?;
        std::fs::rename(&staged, &self.path)?;
        *floors = next;
        Ok(())
    }
}

/// A binding that resolved, with what the owner wrote.
#[derive(Debug, Clone)]
pub struct Live {
    pub resolved: ResolvedBinding,
    pub binding: DiscordBinding,
}

impl Live {
    fn epochs(&self) -> DiscordEpochs {
        DiscordEpochs {
            generation: self.resolved.generation,
            policy: self.resolved.policy,
        }
    }
}

struct Connection {
    credential: CredentialDigest,
    /// Whether the credential it was made with is still the stored one; the reply service asks
    /// it through its binding source, so a connection that lost it sends nothing more.
    credential_valid: Arc<AtomicBool>,
    name: String,
    channel: DiscordId,
    generation: ConnectionGeneration,
    adapter: Arc<DiscordAdapter>,
    reply: ReplyService,
    backoff_until_ms: Mutex<i64>,
}

pub struct DiscordHost {
    config_dir: PathBuf,
    sidebar: PathBuf,
    epochs: DiscordEpochStore,
    floors: FloorStore,
    runtime: WeakAgentRuntime,
    storage: StorageHandle,
    registry: Arc<ApprovalRegistry>,
    clock: Arc<dyn Clock>,
    /// The references handed to the agent; one table for every connection of this core.
    refs: Arc<IssuedRefs>,
    connector: Arc<dyn Connector>,
    connections: Mutex<HashMap<String, Arc<Connection>>>,
    retry_at_ms: Mutex<HashMap<String, i64>>,
    /// What the supervisor last saw of each binding, for the read-only status.
    observations: ObservationBook,
    status: Arc<StatusHub>,
    /// One tick at a time.
    tick_gate: tokio::sync::Mutex<()>,
    closing: AtomicBool,
    wake: Notify,
}

pub struct DiscordHostParts {
    pub config_dir: PathBuf,
    pub sidebar: PathBuf,
    pub runtime: WeakAgentRuntime,
    pub storage: StorageHandle,
    pub registry: Arc<ApprovalRegistry>,
    pub clock: Arc<dyn Clock>,
    pub connector: Arc<dyn Connector>,
}

impl DiscordHost {
    /// # Errors
    /// The epoch ledger exists but cannot be read: starting from nothing would issue values
    /// that were issued before.
    pub fn open(
        parts: DiscordHostParts,
    ) -> Result<Arc<Self>, crate::discord_epoch_store::EpochStoreError> {
        let epochs = DiscordEpochStore::open(parts.config_dir.join("discord-epochs.json"))?;
        let floors = FloorStore::open(parts.config_dir.join("discord-floors.json"));
        let host = Arc::new(Self {
            config_dir: parts.config_dir,
            sidebar: parts.sidebar,
            epochs,
            floors,
            runtime: parts.runtime,
            storage: parts.storage,
            registry: parts.registry,
            refs: Arc::new(IssuedRefs::new(parts.clock.clone())),
            clock: parts.clock,
            connector: parts.connector,
            connections: Mutex::default(),
            retry_at_ms: Mutex::default(),
            observations: ObservationBook::default(),
            status: Arc::default(),
            tick_gate: tokio::sync::Mutex::new(()),
            closing: AtomicBool::new(false),
            wake: Notify::new(),
        });
        register_save_observer(&host.config_dir, Arc::downgrade(&host));
        Ok(host)
    }

    fn runtime(&self) -> Option<AgentRuntime> {
        self.runtime.upgrade()
    }

    /// The owner's user-only configuration as it stands now, recorded in the ledger. `None`
    /// when it cannot be read or the observation cannot be saved: nothing is authorized on
    /// an older snapshot.
    fn observed(&self) -> Option<DiscordConfig> {
        let discord = config::Config::load_discord_settings(&self.config_dir).ok()?;
        self.epochs.observe(&discord).ok()?;
        Some(discord)
    }

    /// Record the configuration as saved. Called after every settings write, so a change
    /// that is undone before the next use is still seen as the two transitions it was.
    pub fn observe_saved(&self) {
        let _ = self.observed();
        self.wake.notify_one();
        self.status.signal().raise();
    }

    #[cfg(test)]
    pub(super) fn refs(&self) -> &IssuedRefs {
        &self.refs
    }

    /// Every binding that resolves now, judged afresh.
    pub fn live(&self) -> Vec<Live> {
        let Some(runtime) = self.runtime() else {
            return Vec::new();
        };
        let Some(discord) = self.observed() else {
            return Vec::new();
        };
        let Ok(document) = SidebarStore::new(self.sidebar.clone()).read_unlocked() else {
            return Vec::new();
        };
        let ledger = self.epochs.snapshot();
        resolve_all(
            &discord,
            &ledger,
            &document.sidebar.projects,
            &document.sidebar.threads,
            |thread| {
                runtime
                    .with_storage_reader(|db| db.thread(thread))
                    .ok()
                    .flatten()
                    .flatten()
            },
            |run| runtime.is_saved_discord_intake(run),
        )
        .into_iter()
        .filter_map(|(name, result)| {
            let resolved = result.ok()?;
            let binding = discord.bindings.get(&name)?.clone();
            Some(Live { resolved, binding })
        })
        .collect()
    }

    /// The resolved bindings, for the runtime's authority question.
    pub fn resolved(&self) -> Vec<ResolvedBinding> {
        self.live().into_iter().map(|live| live.resolved).collect()
    }

    fn current(&self, name: &str, generation: ConnectionGeneration) -> Option<CurrentBinding> {
        self.live().into_iter().find_map(|live| {
            (live.resolved.name == name && live.resolved.generation == generation).then(|| {
                CurrentBinding {
                    epochs: live.epochs(),
                    binding: live.binding,
                }
            })
        })
    }

    /// What becomes of the replies the owner approves, as the reply service of the named
    /// connection tells it.
    #[cfg(test)]
    pub(super) fn approved_outcomes(
        &self,
        name: &str,
    ) -> Option<tokio::sync::broadcast::Receiver<super::reply::ApprovedReplyOutcome>> {
        Some(self.connection(name)?.reply.approved_outcomes())
    }

    /// Turns true once the reply service of the named connection is told to stop.
    #[cfg(test)]
    pub(super) fn reply_stopping(&self, name: &str) -> Option<tokio::sync::watch::Receiver<bool>> {
        Some(self.connection(name)?.reply.stopping())
    }

    fn connection(&self, name: &str) -> Option<Arc<Connection>> {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    /// The connection and the binding a tool call belongs to, or nothing.
    fn caller_connection(&self, caller: &DiscordCaller) -> Option<(Arc<Connection>, Live)> {
        let root = std::fs::canonicalize(&caller.project_root).ok()?;
        let live = self.live().into_iter().find(|live| {
            live.resolved.root == root
                && live.resolved.generation == caller.generation
                && live.resolved.thread == caller.thread
        })?;
        let connection = self.connection(&live.resolved.name)?;
        (connection.generation == caller.generation).then_some((connection, live))
    }

    /// The owner saved the configuration with a live verified local connection. Replies
    /// that were stopped are lifted for a binding that was not enabled and now is, and for
    /// one whose `auto_reply` was off and now is on: that is the owner's explicit
    /// re-enabling. No other path lifts a stop, and a message whose POST may have gone out
    /// is never answered again.
    pub fn owner_saved(&self, before: &DiscordConfig) {
        // The transition is judged between the effective configurations, not the text of the
        // file that was written: an included file that still wins leaves a save without effect. Without
        // an observed new configuration nothing is lifted.
        let Some(after) = self.observed() else {
            return;
        };
        let after = &after;
        let key = |b: &DiscordBinding| (b.bot_user_id.to_string(), b.channel_id.to_string());
        let enabled: std::collections::BTreeSet<_> = before
            .bindings
            .values()
            .filter(|b| b.enabled)
            .map(key)
            .collect();
        let automatic: std::collections::BTreeSet<_> = before
            .bindings
            .values()
            .filter(|b| b.enabled && b.auto_reply)
            .map(key)
            .collect();
        let owner = Provenance::human(
            Surface::Desktop,
            ClientId::new("verified-local-settings-save").expect("a fixed client id"),
        );
        for binding in after.bindings.values().filter(|b| b.enabled) {
            let (bot, channel) = key(binding);
            let turned_on = !enabled.contains(&(bot.clone(), channel.clone()))
                || (binding.auto_reply && !automatic.contains(&(bot.clone(), channel.clone())));
            if !turned_on {
                continue;
            }
            let connection = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .find(|c| c.channel == binding.channel_id)
                .cloned();
            let lifted = match connection {
                Some(connection) => connection.reply.reenable_auto_reply(&owner).is_ok(),
                None => false,
            };
            if !lifted && self.storage.reenable_discord_replies(bot, channel).is_err() {
                tracing::warn!("the owner's re-enabling of Discord replies could not be recorded");
            }
        }
        self.wake.notify_one();
        self.status.signal().raise();
    }

    /// End the host with the core: connections stop and their replies are settled.
    pub async fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        self.wake.notify_one();
        let connections: Vec<_> = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, connection)| connection)
            .collect();
        for connection in connections {
            connection.reply.shutdown().await;
        }
    }

    /// Poll until `stop` completes.
    pub async fn run(self: Arc<Self>, stop: tokio::sync::oneshot::Receiver<()>) {
        tokio::pin!(stop);
        loop {
            self.tick().await;
            tokio::select! {
                _ = &mut stop => break,
                () = self.wake.notified() => {}
                () = tokio::time::sleep(POLL_INTERVAL) => {}
            }
            if self.closing.load(Ordering::Acquire) {
                break;
            }
        }
        self.shutdown().await;
    }

    /// One pass over every binding: bring connections in line with the owner's bindings,
    /// then walk each channel.
    pub async fn tick(self: &Arc<Self>) {
        let _gate = self.tick_gate.lock().await;
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let live = self.live();
        let names: Vec<(String, ConnectionGeneration)> = live
            .iter()
            .map(|l| (l.resolved.name.clone(), l.resolved.generation))
            .collect();
        self.observations.retain_live(&names);
        let stale: Vec<Arc<Connection>> = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let names: Vec<String> = connections
                .iter()
                .filter(|(name, connection)| {
                    !live.iter().any(|l| {
                        l.resolved.name == **name && connection.generation == l.resolved.generation
                    })
                })
                .map(|(name, _)| name.clone())
                .collect();
            names
                .into_iter()
                .filter_map(|name| connections.remove(&name))
                .collect()
        };
        for connection in stale {
            connection.reply.shutdown().await;
        }
        for l in &live {
            let connection = match self.connection(&l.resolved.name) {
                Some(connection) => connection,
                None => match self.bring_up(l).await {
                    Some(connection) => connection,
                    None => continue,
                },
            };
            self.poll(&connection, l).await;
        }
        self.status.signal().raise();
    }

    async fn bring_up(self: &Arc<Self>, live: &Live) -> Option<Arc<Connection>> {
        let name = live.resolved.name.clone();
        let now = self.clock.now_ms();
        {
            let retry = self
                .retry_at_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retry.get(&name).is_some_and(|at| now < *at) {
                return None;
            }
        }
        let later = |host: &Self| {
            host.retry_at_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(name.clone(), now + CONNECT_RETRY_MS);
        };
        let generation = live.resolved.generation;
        if self.observations.connecting(&name, generation) {
            self.status.signal().raise();
        }
        let failed = |host: &Self, problem| {
            host.observations
                .problem(&name, generation, problem, Some(now + CONNECT_RETRY_MS));
            host.status.signal().raise();
        };
        let (adapter, credential) = match self.connector.connect(&live.binding).await {
            Ok(connected) => (Arc::new(connected.adapter), connected.credential),
            Err(failure) => {
                tracing::warn!(?failure, "a Discord connection could not be made");
                failed(
                    self,
                    match failure {
                        ConnectFailure::Credential(failure) => problem_of_credential(failure),
                        ConnectFailure::Transport => DiscordProblem::Network,
                    },
                );
                later(self);
                return None;
            }
        };
        let pause = |reason: DiscordReplyPause| {
            let _ = self.storage.pause_discord_replies(
                live.binding.bot_user_id.to_string(),
                live.binding.channel_id.to_string(),
                reason,
                now,
            );
        };
        if let Err(error) = adapter.verify().await {
            tracing::warn!(?error, "a Discord connection was not verified");
            match error {
                VerifyError::Rest(RestError::Unauthorized) => {
                    pause(DiscordReplyPause::Unauthorized);
                }
                VerifyError::Rest(RestError::Forbidden) => pause(DiscordReplyPause::Forbidden),
                VerifyError::BotMismatch | VerifyError::ChannelMismatch => {
                    pause(DiscordReplyPause::Identity);
                }
                _ => {}
            }
            failed(self, problem_of_verify(error));
            later(self);
            return None;
        }
        let credential_valid = Arc::new(AtomicBool::new(true));
        let source = {
            let weak: Weak<Self> = Arc::downgrade(self);
            let (name, generation) = (name.clone(), live.resolved.generation);
            let valid = credential_valid.clone();
            move || {
                if !valid.load(Ordering::Acquire) {
                    return None;
                }
                weak.upgrade()?.current(&name, generation)
            }
        };
        let reply = ReplyService::open(
            self.storage.clone(),
            adapter.clone(),
            self.registry.clone(),
            Arc::new(source),
            self.clock.clone(),
            self.refs.clone(),
        )
        .map_err(|error| tracing::warn!(%error, "the Discord reply ledger could not be used"))
        .ok();
        let Some(reply) = reply else {
            failed(self, DiscordProblem::LedgerUnavailable);
            return None;
        };
        reply.set_status_signal(self.status.signal());
        let connection = Arc::new(Connection {
            credential,
            credential_valid,
            name: name.clone(),
            channel: live.binding.channel_id.clone(),
            generation: live.resolved.generation,
            adapter,
            reply,
            backoff_until_ms: Mutex::new(0),
        });
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name, connection.clone());
        self.observations
            .connected(&connection.name, connection.generation, self.clock.now_ms());
        self.status.signal().raise();
        Some(connection)
    }

    /// Forget `connection` and look at the binding again later. A late call for an old
    /// connection leaves a newer one of the same name and generation alone.
    fn drop_connection(&self, connection: &Arc<Connection>) {
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !connections
            .get(&connection.name)
            .is_some_and(|c| Arc::ptr_eq(c, connection))
        {
            return;
        }
        connections.remove(&connection.name);
        drop(connections);
        self.retry_at_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                connection.name.clone(),
                self.clock.now_ms() + CONNECT_RETRY_MS,
            );
    }

    /// End a connection whose credential is gone: it sends nothing more (the transport itself
    /// refuses, this only tidies), what waits for the owner lapses, and the next tick connects
    /// again from the keyring. Called from the poller and the tool entries, never from the
    /// approval task, which `shutdown` would wait for.
    async fn end_connection(&self, connection: &Arc<Connection>) {
        connection.credential_valid.store(false, Ordering::Release);
        self.drop_connection(connection);
        connection.reply.shutdown().await;
    }

    /// Whether the credential stored now is the one the connection was made with. A removed,
    /// locked or replaced entry ends the connection: nothing more is sent through it, what
    /// waits for the owner lapses, and the next tick connects again from the keyring.
    async fn credential_holds(
        &self,
        connection: &Arc<Connection>,
        binding: &DiscordBinding,
    ) -> bool {
        let problem = match self.connector.credential(binding).await {
            Ok(now) if now == connection.credential => return true,
            Ok(_) => DiscordProblem::CredentialChanged,
            Err(ConnectFailure::Credential(failure)) => problem_of_credential(failure),
            Err(ConnectFailure::Transport) => DiscordProblem::Network,
        };
        self.note_problem(
            connection,
            problem,
            Some(self.clock.now_ms() + CONNECT_RETRY_MS),
        );
        self.end_connection(connection).await;
        false
    }

    fn is_current(&self, connection: &Arc<Connection>) -> bool {
        self.connection(&connection.name)
            .is_some_and(|held| Arc::ptr_eq(&held, connection))
    }

    /// Record what went wrong with `connection`, unless a newer connection of the binding
    /// has taken its place: a late result of an old one never rewrites the current view.
    fn note_problem(
        &self,
        connection: &Arc<Connection>,
        problem: DiscordProblem,
        next_attempt_at_ms: Option<i64>,
    ) {
        if self.is_current(connection) {
            self.observations.problem(
                &connection.name,
                connection.generation,
                problem,
                next_attempt_at_ms,
            );
            self.status.signal().raise();
        }
    }

    /// Walk the channel from the stored position, a bounded number of pages.
    async fn poll(self: &Arc<Self>, connection: &Arc<Connection>, live: &Live) {
        let Some(runtime) = self.runtime() else {
            return;
        };
        if !self.credential_holds(connection, &live.binding).await {
            return;
        }
        let now = self.clock.now_ms();
        if now
            < *connection
                .backoff_until_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return;
        }
        let epochs = live.epochs();
        let channel = live.binding.channel_id.to_string();
        let Ok(state) = self.storage.discord_scan_state(channel.clone()) else {
            return;
        };
        let outcome = async {
            let initialized = state
                .as_ref()
                .is_some_and(|s| s.initialized && s.generation == epochs.generation.get());
            if !initialized {
                return self.baseline(&runtime, connection, live).await;
            }
            let state = state.expect("initialized implies a state");
            let cursor = state
                .cursor
                .as_deref()
                .and_then(|c| DiscordId::try_from(c).ok());
            let mut scan = match (state.scan_upper.as_deref(), state.scan_before.as_deref()) {
                (Some(upper), Some(before)) => {
                    match (DiscordId::try_from(upper), DiscordId::try_from(before)) {
                        (Ok(upper), Ok(before)) => Some(HistoryScan::resume(upper, cursor, before)),
                        _ => return Err(RestError::Malformed),
                    }
                }
                _ => connection.adapter.begin_scan(cursor).await?,
            };
            let mut lookups: HashMap<DiscordId, Option<Vec<DiscordId>>> = HashMap::new();
            for _ in 0..PAGES_PER_TICK {
                let Some(scan) = scan.as_mut() else {
                    break;
                };
                let step = connection.adapter.scan_page(scan).await?;
                let mut scanned = Vec::new();
                for message in step.page.messages {
                    let roles = if message.kind == config::AuthorKind::Human
                        && live.binding.requires_role_resolution(&message.author)
                    {
                        if !lookups.contains_key(&message.author) {
                            let found = if lookups.len() < MEMBER_LOOKUPS_PER_TICK {
                                match connection.adapter.member_roles(&message.author).await {
                                    Ok(MemberRoles::Resolved(roles)) => Some(roles),
                                    Ok(MemberRoles::NotAMember) => None,
                                    Err(
                                        error @ (RestError::Unauthorized
                                        | RestError::CredentialLost),
                                    ) => {
                                        return Err(error);
                                    }
                                    Err(_) => None,
                                }
                            } else {
                                None
                            };
                            lookups.insert(message.author.clone(), found);
                        }
                        lookups.get(&message.author).cloned().flatten()
                    } else {
                        Some(Vec::new())
                    };
                    scanned.push(ScannedMessage { message, roles });
                }
                let progress = if step.complete {
                    DiscordPageProgress::Complete {
                        upper: scan.upper().to_string(),
                    }
                } else {
                    DiscordPageProgress::Continue {
                        upper: scan.upper().to_string(),
                        before: scan.next_before().to_string(),
                    }
                };
                // A binding that moved while the page was read is walked again:
                let Some(current) = self
                    .current(&live.resolved.name, epochs.generation)
                    .filter(|current| current.epochs == epochs)
                else {
                    // The roles were judged under `epochs`: under any other version they
                    // may be wrong (a role block added since), so nothing is committed and
                    // the cursor stays; the next tick walks the page again.
                    return Ok(());
                };
                if runtime
                    .commit_discord_page(&current.binding, current.epochs, &scanned, progress)
                    .is_err()
                {
                    return Ok(());
                }
                if step.complete {
                    break;
                }
            }
            Ok(())
        }
        .await;
        if outcome == Err(RestError::CredentialLost) {
            self.end_connection(connection).await;
            return;
        }
        if let Err(error) = outcome {
            self.on_poll_error(connection, live, error, now);
        } else if self.is_current(connection)
            && self
                .observations
                .poll_succeeded(&connection.name, connection.generation)
        {
            self.status.signal().raise();
        }
    }

    async fn baseline(
        &self,
        runtime: &AgentRuntime,
        connection: &Connection,
        live: &Live,
    ) -> Result<(), RestError> {
        let (latest, floor) = match connection.adapter.baseline().await? {
            Baseline::EmptyChannel => (None, Floor::Empty),
            Baseline::At(id) => (Some(id.to_string()), Floor::At(id)),
        };
        let epochs = live.epochs();
        if self
            .current(&live.resolved.name, epochs.generation)
            .is_none_or(|current| current.epochs != epochs)
        {
            return Ok(());
        }
        // The floor first: a committed baseline must always have one.
        if self
            .floors
            .set(&live.binding.channel_id, epochs.generation, &floor)
            .is_err()
        {
            return Ok(());
        }
        let _ = runtime.commit_discord_page(
            &live.binding,
            epochs,
            &[],
            DiscordPageProgress::Baseline { latest },
        );
        Ok(())
    }

    fn on_poll_error(&self, connection: &Arc<Connection>, live: &Live, error: RestError, now: i64) {
        let channel = live.binding.channel_id.to_string();
        let generation = live.resolved.generation.get();
        match error {
            RestError::RateLimited { retry_after, .. } => {
                let wait = i64::try_from(retry_after.as_millis()).unwrap_or(i64::MAX);
                let until = now.saturating_add(wait);
                *connection
                    .backoff_until_ms
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = until;
                self.note_problem(connection, DiscordProblem::RateLimited, Some(until));
            }
            RestError::Unauthorized => {
                self.note_problem(
                    connection,
                    DiscordProblem::TokenRejected,
                    Some(now + CONNECT_RETRY_MS),
                );
                let _ = self.storage.pause_discord_replies(
                    live.binding.bot_user_id.to_string(),
                    channel.clone(),
                    DiscordReplyPause::Unauthorized,
                    now,
                );
                let _ = self
                    .storage
                    .mark_discord_sync_incomplete(channel, generation);
                self.drop_connection(connection);
            }
            RestError::Forbidden | RestError::HistoryUnavailable => {
                self.note_problem(
                    connection,
                    if error == RestError::Forbidden {
                        DiscordProblem::PermissionDenied
                    } else {
                        DiscordProblem::HistoryPermissionMissing
                    },
                    Some(now + CONNECT_RETRY_MS),
                );
                let _ = self
                    .storage
                    .mark_discord_sync_incomplete(channel, generation);
                if let Some(runtime) = self.runtime() {
                    runtime.report_discord_sync_incomplete(&live.binding.intake_thread);
                }
                // The bot's permissions are looked at again before anything else is read.
                self.drop_connection(connection);
            }
            other => {
                self.note_problem(connection, problem_of_rest(other), None);
            }
        }
    }
}

#[async_trait::async_trait]
impl DiscordToolSink for DiscordHost {
    async fn read(
        &self,
        caller: &DiscordCaller,
        cursor: Option<String>,
        limit: Option<u8>,
    ) -> DiscordToolAnswer {
        let Some((connection, live)) = self.caller_connection(caller) else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return DiscordToolAnswer::Unavailable;
        }
        let Some(floor) = self
            .floors
            .get(&live.binding.channel_id, live.resolved.generation)
        else {
            return DiscordToolAnswer::Unavailable;
        };
        let epochs = live.epochs();
        let line = read::read(
            &connection.adapter,
            &self.refs,
            &live.binding,
            &epochs,
            &floor,
            cursor.as_deref(),
            limit.map(usize::from),
        )
        .await;
        // The history and the members were fetched while the owner may have saved a block, a
        // new generation or a stop: what was read is handed over only if the binding is still
        // under the versions it was judged under, the configuration can be observed again, and
        // the run is still the live one. Otherwise it is dropped unseen.
        let unchanged = self
            .current(&live.resolved.name, epochs.generation)
            .is_some_and(|now| now.epochs == epochs)
            && caller.live.is_live();
        match line {
            Some(line) if unchanged => DiscordToolAnswer::Json(line),
            _ => DiscordToolAnswer::Unavailable,
        }
    }

    async fn reply(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
        text: String,
    ) -> DiscordToolAnswer {
        let Some((connection, live)) = self.caller_connection(caller) else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return DiscordToolAnswer::Unavailable;
        }
        let alive = caller.live.clone();
        let status = connection
            .reply
            .reply(ReplyCall {
                run_id: caller.run.to_string(),
                thread_id: Some(caller.thread.clone()),
                call_id: caller.call_id.clone(),
                message_ref,
                text,
                live: Some(Arc::new(move || alive.is_live())),
            })
            .await;
        DiscordToolAnswer::Json(json!({"status": status.as_str()}).to_string())
    }

    fn attention_changed(&self) {
        self.status.signal().raise();
    }
}

impl DiscordHost {
    /// The prepared status views and where their changes go.
    pub fn status_hub(&self) -> Arc<StatusHub> {
        self.status.clone()
    }

    /// The status of every registered project, composed from what the host holds. It reads
    /// and never writes: no ledger observation, no verification, no keyring, no read mark.
    fn compose_status(&self) -> Composed {
        let Some(runtime) = self.runtime() else {
            return Err(DiscordObservationFailure::DiscordUnavailable);
        };
        let discord = config::Config::load_discord_settings(&self.config_dir)
            .map_err(|_| DiscordObservationFailure::SettingsUnreadable)?;
        let document = SidebarStore::new(self.sidebar.clone())
            .read_unlocked()
            .map_err(|_| DiscordObservationFailure::StateUnreadable)?;
        let ledger = self.epochs.snapshot();
        let facts = Facts {
            discord: &discord,
            ledger: &ledger,
            projects: &document.sidebar.projects,
            threads: &document.sidebar.threads,
            stored_thread: &|thread| {
                runtime
                    .with_storage_reader(|db| db.thread(thread))
                    .ok()
                    .flatten()
                    .flatten()
            },
            intake_run: &|run| runtime.is_saved_discord_intake(run),
            observations: &self.observations,
            reply_pause: &|binding| {
                self.storage
                    .discord_reply_pause(
                        binding.bot_user_id.to_string(),
                        binding.channel_id.to_string(),
                    )
                    .map_err(|_| ())
            },
            scan_state: &|binding| {
                self.storage
                    .discord_scan_state(binding.channel_id.to_string())
                    .map_err(|_| ())
            },
            reply_faulted: &|name, generation| {
                self.connection(name)
                    .filter(|connection| connection.generation == generation)
                    .is_some_and(|connection| connection.reply.is_faulted())
            },
        };
        Ok(super::status::compose(&facts))
    }

    /// Compose the views again and publish the projects whose view changed.
    pub fn refresh_status(&self) {
        let _one = self
            .status
            .composing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let composed = self.compose_status();
        self.status.apply(composed);
    }

    /// The status of one registered project. The prepared view is read as it is; a project
    /// that has none yet is composed once, without publishing anything.
    pub fn project_status(&self, project: &ProjectId) -> ProjectDiscordStatus {
        if let Some(status) = self.status.get(project) {
            return status;
        }
        let _one = self
            .status
            .composing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let composed = self.compose_status();
        self.status.fill_missing(&composed, project);
        self.status.get(project).unwrap_or(ProjectDiscordStatus {
            project: project.clone(),
            revision: 0,
            binding_status: DiscordBindingStatus::Unobserved {
                reason: DiscordObservationFailure::StateUnreadable,
            },
        })
    }

    /// Keep the status views current until `stop` completes. Its own signal wakes it, never
    /// the poll's `wake`, so a status update starts no poll and waits for no tick.
    pub async fn run_status(self: Arc<Self>, stop: tokio::sync::oneshot::Receiver<()>) {
        tokio::pin!(stop);
        let signal = self.status.signal();
        loop {
            let host = self.clone();
            let _ = tokio::task::spawn_blocking(move || host.refresh_status()).await;
            tokio::select! {
                _ = &mut stop => break,
                () = signal.raised() => {}
            }
        }
    }
}

impl StatusSource for DiscordHost {
    fn status(&self, project: &ProjectId) -> ProjectDiscordStatus {
        self.project_status(project)
    }
}

type SaveObservers = Mutex<Vec<(PathBuf, Weak<DiscordHost>)>>;

fn save_observers() -> &'static SaveObservers {
    static OBSERVERS: std::sync::OnceLock<SaveObservers> = std::sync::OnceLock::new();
    OBSERVERS.get_or_init(Mutex::default)
}

fn register_save_observer(dir: &std::path::Path, host: Weak<DiscordHost>) {
    let mut observers = save_observers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    observers.retain(|(_, weak)| weak.strong_count() > 0);
    observers.push((dir.to_owned(), host));
}

fn hosts_of(dir: &std::path::Path) -> Vec<Arc<DiscordHost>> {
    save_observers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(path, _)| path == dir)
        .filter_map(|(_, weak)| weak.upgrade())
        .collect()
}

/// The settings file in `dir` was just replaced: every host reading that directory records
/// the new configuration in its ledger at once.
pub(crate) fn observe_saved(dir: &std::path::Path) {
    for host in hosts_of(dir) {
        host.observe_saved();
    }
}

/// The effective Discord configuration of `dir` as it stands, read strictly. A save takes it
/// before it writes; `None` when it cannot be read.
pub(crate) fn effective_before(dir: &std::path::Path) -> Option<DiscordConfig> {
    config::Config::load_discord_settings(dir).ok()
}

/// A save made by a live verified local human replaced the effective configuration `before`
/// by the one now in the files: a binding that was not enabled and now is has its stopped
/// replies lifted (see [`DiscordHost::owner_saved`]). Any other save never does, and one
/// whose effective configuration is unchanged or unknown lifts nothing.
pub(crate) fn owner_saved(
    dir: &std::path::Path,
    before: Option<&DiscordConfig>,
    verified: Option<&crate::issue_submission::VerifiedLocal>,
) {
    let Some(before) = before else {
        return;
    };
    if !verified.is_some_and(|owner| owner.is_live()) {
        return;
    }
    for host in hosts_of(dir) {
        host.owner_saved(before);
    }
}

/// Compose the Discord host of a core and declare it to the runtime: the authority that
/// decides whether an intake run is current, and the sink behind the two tools. Nothing
/// polls until the bootstrap runs [`DiscordHost::run`]. A ledger that cannot be read leaves
/// Discord unavailable for this start (nothing is declared, so no intake run is accepted)
/// and does not stop the core.
pub fn install(
    runtime: &AgentRuntime,
    config_dir: &std::path::Path,
    storage: StorageHandle,
    connector: Arc<dyn Connector>,
) -> Option<Arc<DiscordHost>> {
    let host = match DiscordHost::open(DiscordHostParts {
        config_dir: config_dir.to_owned(),
        sidebar: config_dir.join("sidebar.json"),
        runtime: runtime.downgrade(),
        storage,
        registry: ApprovalRegistry::for_bus(&runtime.event_bus()),
        clock: Arc::new(super::reply::SystemClock),
        connector,
    }) {
        Ok(host) => host,
        Err(error) => {
            tracing::warn!(%error, "Discord is unavailable: its epoch ledger cannot be read");
            return None;
        }
    };
    runtime.declare_discord_intake(authority_of(&host));
    runtime.declare_discord_tools(host.clone());
    Some(host)
}

impl DiscordHost {
    /// The configuration of an intake run for `thread`, when the owner's current binding
    /// names that thread as its intake. The caller's own configuration is not consulted:
    /// the purpose, the project and the shape come from here.
    pub(crate) fn intake_config(&self, thread: &str) -> Option<runtime::RunConfig> {
        let live = self
            .live()
            .into_iter()
            .find(|l| l.resolved.thread == thread)?;
        Some(runtime::RunConfig {
            project_root: Some(live.resolved.root),
            purpose: runtime::RunPurpose::DiscordIntake {
                generation: live.resolved.generation,
            },
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        })
    }
}

/// The intake configuration of `thread` as the host in `dir` would start it, or `None` when
/// no running host of that directory has a current binding naming the thread.
pub(crate) fn intake_config(dir: &std::path::Path, thread: &str) -> Option<runtime::RunConfig> {
    hosts_of(dir)
        .into_iter()
        .find_map(|host| host.intake_config(thread))
}

/// The runtime's authority question, answered from a fresh resolution of the owner's
/// bindings each time.
pub(crate) fn authority_of(
    host: &Arc<DiscordHost>,
) -> Arc<dyn runtime::discord_intake::DiscordIntakeAuthority> {
    let weak = Arc::downgrade(host);
    crate::discord_binding::BindingAuthority::new(move || {
        weak.upgrade()
            .map(|host| host.resolved())
            .unwrap_or_default()
    })
}
