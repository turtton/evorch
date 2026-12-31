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
//! - **One adapter per source.** A source is one parent channel of an intake (ADR 0049 §1); a
//!   single source is the same path with one entry. Each has its own HTTP client, so its own
//!   route limits, while what Discord limits for the whole bot is held here: a global `429`
//!   holds every source of that bot, a route `429` and a `403` only their own source, and a
//!   `401` every source made with that credential.
//! - **Sources take turns.** A tick shares its pages and member lookups among the sources and
//!   starts at a different one each time; what one source cannot finish keeps its stored
//!   position for the next tick, so none is starved and a long gap in one never moves another's.
//! - **No connection without a verified bot.** A binding is served only after the adapter's
//!   `verify` succeeded; `401` and an identity mismatch stop replies in the ledger.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use config::{ConnectionGeneration, DiscordBinding, DiscordConfig, DiscordEpochs, DiscordId};
use runtime::discord_delivery::ScannedMessage;
use runtime::discord_tools::{DiscordCaller, DiscordToolAnswer, DiscordToolSink};
use runtime::{AgentRuntime, WeakAgentRuntime};
use sandbox::approval::ApprovalRegistry;
use serde_json::json;
use storage::StorageHandle;
use storage::discord_candidate::DiscordCandidateSource;
use storage::discord_notice::{DiscordPageProgress, DiscordSourceEpoch};
use storage::discord_reply::DiscordReplyPause;
use storage::discord_role::DiscordRoleObservation;
use storage::thread_root_start::StartKind;
use tokio::sync::Notify;
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::ids::{ClientId, ProjectId};
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordChannelHint, DiscordGuildHint, DiscordObservationFailure,
    DiscordProblem, DiscordRoleChoice, DiscordWriteScope, ProjectDiscordStatus,
};
use workspace_state::SidebarStore;

use super::adapter::{Baseline, DiscordAdapter, HistoryScan, MemberRoles, PAGE_LIMIT, VerifyError};
use super::candidate::{CandidateCall, CandidateRecheck, CandidateService, Proposed, RereadCall};
use super::credential::{CredentialFailure, open_keyring, resolve_token};
use super::delete::{DeleteCall, DeleteService};
use super::read::{self, Floor};
use super::refs::IssuedRefs;
use super::reply::{BindingSource, Clock, CurrentBinding, ReplyCall, ReplyService};
use super::rest::RestError;
use super::role::{RoleCall, RoleLink, RoleService, StorageHold};
use super::status::{
    Composed, Facts, ObservationBook, StatusHub, StatusSource, problem_of_credential,
    problem_of_rest, problem_of_verify,
};
use crate::discord_binding::{
    ResolvedBinding, canonical, intake_eligibility, lead_eligibility, resolve_all,
};
use crate::discord_epoch_store::{DiscordEpochStore, StorageHighWater};

pub(super) mod threads;

/// Seconds between two looks at the channel.
pub const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// History pages read per tick; the rest of a long gap is read on the next ticks.
const PAGES_PER_TICK: usize = 5;
/// Members looked up per source per tick while judging a page. A page holds at most this many
/// authors, so a source that has the whole tick to itself can always judge a whole page.
const MEMBER_LOOKUPS_PER_TICK: usize = PAGE_LIMIT as usize;
/// History pages read per tick over every source of the host; sources take turns, so one
/// source with a long gap cannot keep another from being read.
const PAGES_PER_TICK_ALL: usize = 12;
/// Members looked up per tick over every source of the host.
const MEMBER_LOOKUPS_PER_TICK_ALL: usize = 100;
/// Posts of one source the owner's screen lists that a tick looks at again (each takes a member
/// lookup off the tick's budget).
pub(super) const POST_RECONFIRMS_PER_TICK: usize = 4;
/// Candidates of one intake a status reads to count what waits and to list the posts.
const CANDIDATES_READ: usize = 200;
const _: () = assert!(MEMBER_LOOKUPS_PER_TICK_ALL >= MEMBER_LOOKUPS_PER_TICK);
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
        super::credential::check_reference(&binding.credential)
            .map_err(ConnectFailure::Credential)?;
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

/// A binding that resolved, with what the owner wrote.
#[derive(Debug, Clone)]
pub struct Live {
    pub resolved: ResolvedBinding,
    pub binding: DiscordBinding,
}

impl Live {
    pub(super) fn epochs(&self) -> DiscordEpochs {
        DiscordEpochs {
            generation: self.resolved.generation,
            policy: self.resolved.policy,
        }
    }
}

/// What one tick may still spend over every source of the host.
struct TickBudget {
    pages: usize,
    lookups: usize,
    /// REST requests the public threads of every source may still spend.
    thread_requests: usize,
    /// [`DiscordHost::role_epoch`] when the tick began.
    role_epoch: u64,
    /// The host clock (milliseconds) when the tick began: what the tick's member lookups showed is
    /// older than any role change reserved or settled since.
    since_ms: i64,
}

struct Connection {
    credential: CredentialDigest,
    /// Whether the credential it was made with is still the stored one; the reply service asks
    /// it through its binding source, so a connection that lost it sends nothing more.
    credential_valid: Arc<AtomicBool>,
    name: String,
    channel: DiscordId,
    /// The bot this connection reads with.
    bot: String,
    generation: ConnectionGeneration,
    adapter: Arc<DiscordAdapter>,
    reply: ReplyService,
    /// `None` when the deletion ledger could not be used: nothing is deleted through this connection
    /// (it reads and replies as before), and the log says why.
    delete: Option<DeleteService>,
    /// `None` when the role ledger could not be used: no role is changed through this connection.
    role: Option<RoleService>,
    /// Names a message as work for the lead the owner chose; reached by the intake's `intake_propose_work`
    /// through the host.
    candidate: CandidateService,
    backoff_until_ms: Mutex<i64>,
}

pub struct DiscordHost {
    config_dir: PathBuf,
    sidebar: PathBuf,
    epochs: DiscordEpochStore,
    /// The saved ledger has not been applied to storage since it changed, or since this host
    /// opened: what it confirms (a source removed, or with a newer policy) is applied before the
    /// next resolution is trusted, and again after a restart.
    retire_due: AtomicBool,
    runtime: WeakAgentRuntime,
    storage: StorageHandle,
    registry: Arc<ApprovalRegistry>,
    clock: Arc<dyn Clock>,
    /// The references handed to the agent; one table for every connection of this core.
    refs: Arc<IssuedRefs>,
    connector: Arc<dyn Connector>,
    connections: Mutex<HashMap<String, Arc<Connection>>>,
    retry_at_ms: Mutex<HashMap<String, i64>>,
    /// Until when a bot's global rate limit holds, by bot: every source of that bot waits.
    bot_backoff_until_ms: Mutex<HashMap<String, i64>>,
    /// Where the next tick starts among the sources, so that none is always last.
    rotation: AtomicUsize,
    /// Where the next look at candidates not confirmed yet starts among a source's.
    /// Counts every reservation and every result of a role change: roles a page or a thread looked
    /// at before the count moved may be one side of the change, so what was judged from them is not
    /// committed (the position stays and the next tick looks again).
    role_epoch: AtomicU64,
    /// A test's own configuration in place of the files: several sources of one intake can only
    /// be made this way, because the configuration format of this build holds one binding per
    /// project; a later change gives users the settings that name several.
    #[cfg(test)]
    config_override: Mutex<Option<DiscordConfig>>,
    /// What the supervisor last saw of each binding, for the read-only status.
    observations: ObservationBook,
    /// Names for the owner's own screen only; see [`super::names`].
    names: Arc<super::names::NameBook>,
    status: Arc<StatusHub>,
    /// One tick at a time.
    tick_gate: tokio::sync::Mutex<()>,
    /// Held from reading the configuration to writing the routes it implies, so that a snapshot that
    /// was read earlier is never applied after a later one.
    route_sync: Mutex<()>,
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
    /// The ledger exists but cannot be used (unreadable, of an earlier layout, or older than
    /// the records storage holds), or the storage high-water cannot be read: starting from
    /// nothing would issue values that were issued before. Discord then stays closed; the error
    /// names the way out ([`crate::discord_epoch_store::EpochStoreError::recovery`]).
    pub fn open(
        parts: DiscordHostParts,
    ) -> Result<Arc<Self>, crate::discord_epoch_store::EpochStoreError> {
        let high_water = parts
            .storage
            .discord_high_water()
            .map_err(|_| crate::discord_epoch_store::EpochStoreError::Unreadable)?;
        let epochs = DiscordEpochStore::open(
            parts.config_dir.join("discord-epochs.json"),
            StorageHighWater {
                generation: high_water.generation,
                policy: high_water.policy,
            },
        )?;
        let host = Arc::new(Self {
            config_dir: parts.config_dir,
            sidebar: parts.sidebar,
            epochs,
            retire_due: AtomicBool::new(true),
            runtime: parts.runtime,
            storage: parts.storage,
            registry: parts.registry,
            refs: Arc::new(IssuedRefs::new(parts.clock.clone())),
            clock: parts.clock,
            connector: parts.connector,
            connections: Mutex::default(),
            retry_at_ms: Mutex::default(),
            bot_backoff_until_ms: Mutex::default(),
            rotation: AtomicUsize::new(0),
            role_epoch: AtomicU64::new(0),
            #[cfg(test)]
            config_override: Mutex::new(None),
            observations: ObservationBook::default(),
            names: Arc::default(),
            status: Arc::default(),
            tick_gate: tokio::sync::Mutex::new(()),
            route_sync: Mutex::new(()),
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
        let discord = self.read_config()?;
        if self.epochs.observe(&discord).ok()? {
            self.retire_due.store(true, Ordering::SeqCst);
        }
        self.retire_confirmed(&discord);
        Some(discord)
    }

    /// The configuration as it stands, read without recording it.
    fn read_config(&self) -> Option<DiscordConfig> {
        #[cfg(test)]
        let overridden = self
            .config_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        #[cfg(not(test))]
        let overridden: Option<DiscordConfig> = None;
        let discord = match overridden {
            Some(discord) => discord,
            None => config::Config::load_discord_settings(&self.config_dir).ok()?,
        };
        Some(discord)
    }

    /// Apply the saved ledger to storage: what a confirmed change left behind is retired, and a
    /// connection the owner removed or moved on takes no more pages. It reads only the ledger,
    /// which was saved before its values were visible, never what resolves at the moment, so a
    /// source that is merely unavailable is not retired and an unreadable configuration (which
    /// never reaches here) retires nothing. What the configuration no longer
    /// quiets ends with it: a parent that has no rule for a role any more (another role chosen, none, or
    /// the rule removed) is no longer held back by the periods the role opened, from the moment the
    /// change is seen. This is no look at anybody, and the periods stay for what was written before. It is idempotent: a failure leaves it due, and a stop
    /// between the save and this leaves it due on the next start.
    fn retire_confirmed(&self, discord: &DiscordConfig) {
        if !self.retire_due.swap(false, Ordering::SeqCst) {
            return;
        }
        let ledger = self.epochs.snapshot();
        let confirmed = ledger
            .sources()
            .into_iter()
            .map(|(channel_id, generation, policy)| DiscordSourceEpoch {
                channel_id,
                generation,
                policy,
            })
            .collect();
        let mut failed = self
            .storage
            .retire_discord_sources(confirmed, ledger.issued_through())
            .is_err();
        let now = self.clock.now_ms();
        for binding in discord.bindings.values() {
            let quieting = binding
                .quiet_roles()
                .iter()
                .map(ToString::to_string)
                .collect();
            failed |= self
                .storage
                .apply_discord_quiet_rules(binding.channel_id.to_string(), quieting, now)
                .is_err();
        }
        if failed {
            self.retire_due.store(true, Ordering::SeqCst);
        }
    }

    /// A stop between saving the ledger and applying it: the ledger takes `discord`, storage is
    /// not told.
    #[cfg(test)]
    pub(super) fn save_ledger_only(&self, discord: &DiscordConfig) {
        self.epochs.observe(discord).unwrap();
    }

    /// Record the configuration as saved. Called after every settings write, so a change
    /// that is undone before the next use is still seen as the two transitions it was.
    pub fn observe_saved(&self) {
        self.sync_candidate_routes();
        self.wake.notify_one();
        self.status.signal().raise();
    }

    #[cfg(test)]
    pub(super) fn name_book(&self) -> &Arc<super::names::NameBook> {
        &self.names
    }

    #[cfg(test)]
    pub(super) fn override_config(&self, discord: Option<DiscordConfig>) {
        *self
            .config_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = discord;
    }

    /// The owner chose (or cleared) the conversation the intake proposes work to, in the test
    /// configuration the host reads.
    #[cfg(test)]
    pub(super) fn override_lead(&self, lead: Option<&str>) {
        if let Some(config) = self
            .config_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            for binding in config.bindings.values_mut() {
                binding.lead_thread = lead.map(str::to_owned);
            }
        }
    }

    /// The next tick starts its round at source `n` (modulo the sources there are).
    #[cfg(test)]
    pub(super) fn rotate_to(&self, n: usize) {
        self.rotation.store(n, Ordering::Relaxed);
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
            |run| saved_start_kind(&runtime, run),
            |thread| recorded_starts(&runtime, thread),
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

    /// How many replies of the named connection still hold their target while the owner decides.
    #[cfg(test)]
    pub(super) fn waiting_replies(&self, name: &str) -> Option<usize> {
        Some(self.connection(name)?.reply.awaiting_targets().len())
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

    /// Where the source of `live` began: messages at or before it are not shown by
    /// `discord_read`. It is stored with the baseline, so a source without one under its
    /// current connection shows nothing.
    fn floor_of(&self, live: &Live) -> Option<Floor> {
        let state = self
            .storage
            .discord_scan_state(live.binding.channel_id.to_string())
            .ok()??;
        if !state.initialized || state.generation != live.resolved.generation.get() {
            return None;
        }
        match state.floor? {
            storage::discord_notice::DiscordFloor::Empty => Some(Floor::Empty),
            storage::discord_notice::DiscordFloor::At(id) => {
                DiscordId::try_from(id.as_str()).ok().map(Floor::At)
            }
        }
    }

    /// The connection and the source a tool call belongs to, or nothing. The caller names its
    /// intake; `source` is the parent channel a handle it holds was issued for. An intake with
    /// several sources and no handle to say which one is not answered: the tool takes no
    /// destination, and a guess would be a source nobody chose.
    fn caller_connection(
        &self,
        caller: &DiscordCaller,
        source: Option<&DiscordId>,
    ) -> Option<(Arc<Connection>, Live)> {
        let root = std::fs::canonicalize(&caller.project_root).ok()?;
        let mut candidates = self.live().into_iter().filter(|live| {
            live.resolved.root == root
                && live.resolved.intake == caller.generation
                && live.resolved.thread == caller.thread
                && source.is_none_or(|channel| live.resolved.channel == *channel)
        });
        let live = candidates.next()?;
        if candidates.next().is_some() {
            return None;
        }
        let connection = self.connection(&live.resolved.name)?;
        (connection.generation == live.resolved.generation).then_some((connection, live))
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
            if let Some(delete) = &connection.delete {
                delete.shutdown();
            }
            if let Some(role) = &connection.role {
                role.shutdown();
            }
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

    /// What the card of a reply says of the post it is for: the conversation the post was handed to
    /// and what that conversation reported. Only when everything ties together: the reply's post has
    /// one live candidate of this intake (found by the warrant a reply-only reference rests on, or by
    /// the message), the candidate was named in the very place the reply is confirmed for (guild,
    /// parent channel, public thread and its subscription, connection generation and policy), and its
    /// conversation is the one the owner has chosen **now**: the policy version does not hold the
    /// chosen conversation, so a candidate of an earlier one is told apart here. Whatever is
    /// missing or does not match leaves the field out; what is sent and approved is not touched.
    fn hand_off_of(
        &self,
        ask: &super::reply::HandOffAsk<'_>,
    ) -> Option<workbench_protocol::namespaces::settings::DiscordReplyHandOff> {
        use storage::discord_candidate::DiscordCandidateOutcome as Word;
        use workbench_protocol::namespaces::settings::{DiscordPostOutcome, DiscordReplyHandOff};
        let super::reply::HandOffAsk {
            call,
            current,
            reply,
        } = ask;
        let CurrentBinding { binding, epochs } = current;
        if call.thread_id.as_deref() != Some(binding.intake_thread.as_str())
            || !reply.is_current(binding, epochs)
        {
            return None;
        }
        let rows = self.waiting_rows(binding)?;
        let row = match reply.warrant() {
            Some(warrant) => {
                if warrant.intake_run_id != call.run_id {
                    return None;
                }
                rows.into_iter()
                    .find(|row| row.candidate_id == warrant.candidate_id)?
            }
            None => rows
                .into_iter()
                .find(|row| row.post.message_id == reply.target().as_str())?,
        };
        let post = &row.post;
        let (thread, subscription) = reply.thread().map_or((None, 0), |(thread, subscription)| {
            (Some(thread.as_str()), subscription)
        });
        if post.message_id != reply.target().as_str()
            || post.guild_id != binding.guild_id.as_str()
            || post.channel_id != reply.parent().as_str()
            || post.thread_id.as_deref() != thread
            || post.subscription != subscription
            || post.generation != epochs.generation.get()
            || post.policy != epochs.policy.get()
            || binding.lead_thread.as_deref() != Some(row.lead_thread.as_str())
        {
            return None;
        }
        let title = self
            .runtime()?
            .with_storage_reader(|db| db.thread(&row.lead_thread))
            .ok()
            .flatten()
            .flatten()?
            .title?;
        let mut conversation = super::names::clean(&title)?;
        while conversation.len() > workbench_protocol::limits::MAX_TITLE_BYTES {
            conversation.pop();
        }
        let reported = match row.outcome {
            None => DiscordPostOutcome::Waiting,
            Some(Word::Accepted) => DiscordPostOutcome::InProgress,
            Some(Word::Declined) => DiscordPostOutcome::Declined,
            Some(Word::Completed) => DiscordPostOutcome::Done,
        };
        let hand_off = DiscordReplyHandOff {
            conversation,
            reported,
        };
        hand_off.validate().ok()?;
        Some(hand_off)
    }

    /// The live candidates of the binding's intake, read from the ledger.
    fn waiting_rows(
        &self,
        binding: &DiscordBinding,
    ) -> Option<Vec<storage::discord_candidate::DiscordCandidateOverview>> {
        self.storage
            .discord_candidate_overview(
                project_key_of(binding)?,
                binding.intake_thread.clone(),
                CANDIDATES_READ,
            )
            .ok()
    }

    /// The messages of the binding's channel the intake has answered under the assignment that
    /// holds now (a reply sent, unknown or awaiting the owner's approval): the posts the owner's
    /// screen lists as answered.
    fn answered_posts(
        &self,
        live: &Live,
        connection: &Connection,
    ) -> std::collections::HashSet<String> {
        use storage::discord_reply::DiscordReplyAttemptState;
        let mut answered: std::collections::HashSet<String> = connection
            .reply
            .awaiting_targets()
            .iter()
            .map(ToString::to_string)
            .collect();
        answered.extend(
            self.storage
                .discord_reply_attempts(live.binding.channel_id.to_string())
                .unwrap_or_default()
                .into_iter()
                .filter(|attempt| {
                    attempt.generation == live.resolved.generation.get()
                        && attempt.policy == live.resolved.policy.get()
                        && matches!(
                            attempt.state,
                            DiscordReplyAttemptState::Sent | DiscordReplyAttemptState::Unknown
                        )
                })
                .map(|attempt| attempt.target_message_id),
        );
        answered
    }

    /// One pass over every binding: bring connections in line with the owner's bindings,
    /// then walk each channel.
    pub async fn tick(self: &Arc<Self>) {
        let _gate = self.tick_gate.lock().await;
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        self.sync_candidate_routes();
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
        // The sources take turns at being first, and the pages and member lookups of a tick are
        // shared among them: a source with a long gap leaves the rest of its gap to the next
        // tick (its position is stored) and never keeps another source from being read.
        let mut budget = TickBudget {
            pages: PAGES_PER_TICK_ALL,
            lookups: MEMBER_LOOKUPS_PER_TICK_ALL,
            thread_requests: threads::REQUESTS_PER_TICK_ALL,
            role_epoch: self.role_epoch.load(Ordering::SeqCst),
            since_ms: self.clock.now_ms(),
        };
        let start = if live.is_empty() {
            0
        } else {
            self.rotation.fetch_add(1, Ordering::Relaxed) % live.len()
        };
        for index in 0..live.len() {
            let l = &live[(start + index) % live.len()];
            let connection = match self.connection(&l.resolved.name) {
                Some(connection) => connection,
                None => match self.bring_up(l).await {
                    Some(connection) => connection,
                    None => continue,
                },
            };
            self.poll(&connection, l, &mut budget).await;
            // The posts the owner's screen lists are judged again on the tick, not when it is
            // opened: what the screen shows is what the core last confirmed.
            let mut again = POST_RECONFIRMS_PER_TICK.min(budget.lookups);
            let allowed = again;
            connection.candidate.reconfirm_due(&mut again).await;
            if again > 0
                && let Some(rows) = self.waiting_rows(&l.binding)
            {
                let answered = if rows.iter().any(|row| {
                    !super::candidate::waits(row)
                        && row.post.generation == l.resolved.generation.get()
                        && row.post.policy == l.resolved.policy.get()
                }) {
                    self.answered_posts(l, &connection)
                } else {
                    std::collections::HashSet::new()
                };
                connection
                    .candidate
                    .confirm_waiting(&rows, &answered, &mut again)
                    .await;
            }
            budget.lookups -= allowed - again;
        }
        self.status.signal().raise();
    }

    /// The owner's choice of the conversation offered the work an intake proposes (`lead_thread`)
    /// is the stored route of the intake, for every binding the configuration holds, enabled or
    /// not and resolving or not: a lead the owner cleared or changed is gone from the route whatever
    /// the connection is doing. A different lead is a new revision that retires the candidates of
    /// the older ones; the same lead changes nothing. A route that cannot be written is tried again
    /// at the next tick.
    fn sync_candidate_routes(&self) {
        let _order = self
            .route_sync
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A configuration that cannot be read changes nothing here: it is no empty one.
        let Some(discord) = self.observed() else {
            return;
        };
        let (wanted, kept) = routes_of(&discord);
        for (key, lead) in &wanted {
            let intake = storage::discord_candidate::DiscordCandidateIntake {
                project_key: key.0.clone(),
                intake_thread: key.1.clone(),
            };
            if let Err(error) = self
                .storage
                .set_discord_candidate_route(intake, lead.clone())
            {
                tracing::warn!(%error, "the Discord hand-off conversation could not be stored");
            }
        }
        // An intake the configuration no longer holds has no lead: a candidate it proposed under
        // an older route stays retired even when the same intake and lead come back later. The
        // route row stays (its revision only goes on); one whose path cannot be identified now is
        // not taken for a removed one.
        let Ok(stored) = self.storage.discord_candidate_led_intakes() else {
            return;
        };
        for intake in stored {
            let key = (intake.project_key.clone(), intake.intake_thread.clone());
            let unidentified = !kept.is_empty() && !std::path::Path::new(&key.0).exists();
            if wanted.contains_key(&key) || kept.contains(&key) || unidentified {
                continue;
            }
            if let Err(error) = self.storage.set_discord_candidate_route(intake, None) {
                tracing::warn!(%error, "the Discord hand-off conversation could not be cleared");
            }
        }
    }

    /// What the configuration says now of the lead of an intake, for a lead that records an
    /// outcome. An unreadable configuration is not an answer.
    pub(super) fn lead_now(
        &self,
        project_key: &str,
        intake_thread: &str,
    ) -> runtime::discord_candidates::DiscordLead {
        match self.read_config() {
            Some(discord) => runtime::discord_candidates::DiscordLead::Named(lead_of(
                &discord,
                project_key,
                intake_thread,
            )),
            None => runtime::discord_candidates::DiscordLead::Unknown,
        }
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
        let held_until = self
            .bot_backoff_until_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&live.binding.bot_user_id.to_string())
            .copied()
            .unwrap_or(0);
        if now < held_until {
            // The bot's global limit holds every source of it, the ones not yet connected too.
            return None;
        }
        if self.observations.connecting(&name, generation) {
            self.status.signal().raise();
        }
        let failed = |host: &Self, problem| {
            host.observations
                .problem(&name, generation, problem, Some(now + CONNECT_RETRY_MS));
            host.status.signal().raise();
        };
        let (adapter, credential) = match self.connector.connect(&live.binding).await {
            Ok(connected) => {
                let mut adapter = connected.adapter;
                adapter.set_role_hold(Arc::new(StorageHold {
                    storage: self.storage.clone(),
                    channel: live.binding.channel_id.to_string(),
                }));
                (Arc::new(adapter), connected.credential)
            }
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
        let observed = match adapter.verify().await {
            Ok(observed) => observed,
            Err(error) => {
                tracing::warn!(?error, "a Discord connection was not verified");
                match error {
                    VerifyError::Rest(RestError::Unauthorized) => {
                        pause(DiscordReplyPause::Unauthorized);
                    }
                    VerifyError::Rest(RestError::Forbidden) => pause(DiscordReplyPause::Forbidden),
                    VerifyError::Rest(RestError::RateLimited {
                        retry_after,
                        global: true,
                    }) => {
                        let wait = i64::try_from(retry_after.as_millis()).unwrap_or(i64::MAX);
                        self.hold_bot_until(&live.binding.bot_user_id, now.saturating_add(wait));
                    }
                    VerifyError::BotMismatch | VerifyError::ChannelMismatch => {
                        pause(DiscordReplyPause::Identity);
                    }
                    _ => {}
                }
                failed(self, problem_of_verify(error));
                later(self);
                return None;
            }
        };
        self.names
            .record_connection(&live.binding.guild_id, &live.binding.channel_id, &observed);
        self.status.signal().raise();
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
        let source: Arc<dyn BindingSource> = Arc::new(source);
        let reply = ReplyService::open(
            self.storage.clone(),
            adapter.clone(),
            self.registry.clone(),
            source.clone(),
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
        reply.set_names(self.names.clone());
        reply.set_hand_off({
            let weak: Weak<Self> = Arc::downgrade(self);
            Arc::new(move |ask| weak.upgrade()?.hand_off_of(ask))
        });
        let delete = DeleteService::open(
            self.storage.clone(),
            adapter.clone(),
            self.registry.clone(),
            source.clone(),
            self.clock.clone(),
            self.refs.clone(),
        )
        .map_err(|error| tracing::error!(%error, "the Discord deletion ledger could not be used; nothing is deleted"))
        .ok();
        let candidate = CandidateService::new(
            self.storage.clone(),
            adapter.clone(),
            source.clone(),
            self.clock.clone(),
            self.refs.clone(),
        );
        candidate.set_names(self.names.clone());
        candidate.set_status_signal(self.status.signal());
        let role = RoleService::open(
            self.storage.clone(),
            adapter.clone(),
            self.registry.clone(),
            source,
            self.clock.clone(),
            self.refs.clone(),
            Arc::new(HostRoleLink {
                host: Arc::downgrade(self),
            }),
        )
        .map_err(|error| tracing::error!(%error, "the Discord role ledger could not be used; no role is changed"))
        .ok();
        let connection = Arc::new(Connection {
            credential,
            credential_valid,
            name: name.clone(),
            channel: live.binding.channel_id.clone(),
            bot: live.binding.bot_user_id.to_string(),
            generation: live.resolved.generation,
            adapter,
            reply,
            delete,
            role,
            candidate,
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
        if let Some(delete) = &connection.delete {
            delete.shutdown();
        }
        if let Some(role) = &connection.role {
            role.shutdown();
        }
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

    /// The held connections that read with `bot`.
    fn connections_of_bot(&self, bot: &DiscordId) -> Vec<Arc<Connection>> {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|held| held.bot == bot.as_str())
            .cloned()
            .collect()
    }

    fn is_current(&self, connection: &Arc<Connection>) -> bool {
        self.connection(&connection.name)
            .is_some_and(|held| Arc::ptr_eq(&held, connection))
    }

    /// Discord's global limit is the bot's: every source that reads with this bot waits until
    /// `until`, whichever channel the request that met the limit was for.
    fn hold_bot_until(&self, bot: &DiscordId, until: i64) {
        let mut held = self
            .bot_backoff_until_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = held.entry(bot.to_string()).or_insert(0);
        *entry = (*entry).max(until);
        drop(held);
        for sibling in self.connections_of_bot(bot) {
            self.note_problem(&sibling, DiscordProblem::RateLimited, Some(until));
        }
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
    async fn poll(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        live: &Live,
        budget: &mut TickBudget,
    ) {
        let Some(runtime) = self.runtime() else {
            return;
        };
        if !self.credential_holds(connection, &live.binding).await {
            return;
        }
        let now = self.clock.now_ms();
        let bot = live.binding.bot_user_id.to_string();
        let bot_until = self
            .bot_backoff_until_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&bot)
            .copied()
            .unwrap_or(0);
        if now
            < bot_until.max(
                *connection
                    .backoff_until_ms
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            || budget.pages == 0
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
                budget.pages -= 1;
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
                if budget.pages == 0 {
                    break;
                }
                budget.pages -= 1;
                let step = connection.adapter.scan_page(scan).await?;
                // Whose role is being changed is read once for the page, and again by the
                // commit, in the transaction that decides: what they wrote meanwhile is not
                // noticed, and is no gap in the sync either.
                let Ok(held) = self.storage.discord_role_quiet_members(channel.clone()) else {
                    return Ok(());
                };
                let mut scanned = Vec::new();
                // A message whose author needs a role check that this tick has no room for is
                // not judged as unresolved and passed: the page is left uncommitted and the
                // position stays, so the next tick reads it again.
                let mut deferred = false;
                for message in step.page.messages {
                    if message.kind == config::AuthorKind::Human
                        && held.iter().any(|held| held == message.author.as_str())
                    {
                        continue;
                    }
                    let roles = if message.kind == config::AuthorKind::Human
                        && live.binding.requires_role_resolution(&message.author)
                    {
                        if !lookups.contains_key(&message.author) {
                            if lookups.len() >= MEMBER_LOOKUPS_PER_TICK || budget.lookups == 0 {
                                deferred = true;
                                break;
                            }
                            budget.lookups -= 1;
                            let found = match connection.adapter.member_roles(&message.author).await
                            {
                                Ok(MemberRoles::Resolved(roles)) => Some(roles),
                                Ok(MemberRoles::NotAMember) => None,
                                // These say nothing about the author: the position stays and
                                // the error is handled like a failed page read.
                                Err(
                                    error @ (RestError::Unauthorized
                                    | RestError::CredentialLost
                                    | RestError::RateLimited { .. }
                                    | RestError::Server(_)),
                                ) => {
                                    return Err(error);
                                }
                                Err(_) => None,
                            };
                            lookups.insert(message.author.clone(), found);
                        }
                        lookups.get(&message.author).cloned().flatten()
                    } else {
                        Some(Vec::new())
                    };
                    scanned.push(ScannedMessage { message, roles });
                }
                if deferred {
                    return Ok(());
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
                // A role change was reserved or settled since this tick began: the roles looked
                // at may be one side of it, so nothing is committed and the next tick looks again.
                if self.role_epoch.load(Ordering::SeqCst) != budget.role_epoch {
                    return Ok(());
                }
                // What the lookups of this tick showed is written in the transaction that commits the
                // page, and only lookups Discord answered with a member count.
                let observation = DiscordRoleObservation {
                    members: lookups
                        .iter()
                        .filter_map(|(user, roles)| {
                            roles.as_ref().map(|roles| {
                                (
                                    user.to_string(),
                                    roles.iter().map(ToString::to_string).collect(),
                                )
                            })
                        })
                        .collect(),
                    since_ms: budget.since_ms,
                    now_ms: self.clock.now_ms(),
                };
                if runtime
                    .commit_discord_page_observing(
                        &current.binding,
                        current.epochs,
                        &scanned,
                        progress,
                        observation,
                    )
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
        // What the source does for its public threads comes after its channel history, and only
        // when that was read: it asks Discord for nothing unless the source discovers threads.
        let outcome = match outcome {
            Ok(()) => self.threads_step(&runtime, connection, live, budget).await,
            failed => failed,
        };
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
        let latest = match connection.adapter.baseline().await? {
            Baseline::EmptyChannel => None,
            Baseline::At(id) => Some(id.to_string()),
        };
        let epochs = live.epochs();
        if self
            .current(&live.resolved.name, epochs.generation)
            .is_none_or(|current| current.epochs != epochs)
        {
            return Ok(());
        }
        // The floor is committed with the baseline, in the one transaction: a committed
        // baseline always has its floor, and a floor never outlives its baseline.
        let _ = runtime.commit_discord_page(
            &live.binding,
            epochs,
            &[],
            DiscordPageProgress::Baseline {
                latest,
                recovered_floor: self.epochs.recovered_floor(),
            },
        );
        Ok(())
    }

    fn on_poll_error(&self, connection: &Arc<Connection>, live: &Live, error: RestError, now: i64) {
        let channel = live.binding.channel_id.to_string();
        let generation = live.resolved.generation.get();
        match error {
            RestError::RateLimited {
                retry_after,
                global,
            } => {
                let wait = i64::try_from(retry_after.as_millis()).unwrap_or(i64::MAX);
                let until = now.saturating_add(wait);
                if global {
                    self.hold_bot_until(&live.binding.bot_user_id, until);
                } else {
                    *connection
                        .backoff_until_ms
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = until;
                }
                self.note_problem(connection, DiscordProblem::RateLimited, Some(until));
            }
            RestError::Unauthorized => {
                // A rejected token is the credential's, not one channel's: every source that
                // was made with it stops, and each one's position is no longer known whole.
                let credential = connection.credential;
                let rejected: Vec<Arc<Connection>> = self
                    .connections
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .values()
                    .filter(|held| held.credential == credential)
                    .cloned()
                    .collect();
                for held in std::iter::once(connection.clone()).chain(
                    rejected
                        .into_iter()
                        .filter(|held| !Arc::ptr_eq(held, connection)),
                ) {
                    self.note_problem(
                        &held,
                        DiscordProblem::TokenRejected,
                        Some(now + CONNECT_RETRY_MS),
                    );
                    let _ = self.storage.pause_discord_replies(
                        held.bot.clone(),
                        held.channel.to_string(),
                        DiscordReplyPause::Unauthorized,
                        now,
                    );
                    let _ = self.storage.mark_discord_sync_incomplete(
                        held.channel.to_string(),
                        held.generation.get(),
                    );
                    self.drop_connection(&held);
                }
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

impl DiscordHost {
    /// The newest messages of one parent channel, or the page a cursor continues at. `source` is the
    /// channel a handle the agent holds names; with none, the intake must have exactly one.
    async fn read_parent(
        &self,
        caller: &DiscordCaller,
        source: Option<DiscordId>,
        cursor: Option<String>,
        limit: Option<u8>,
    ) -> DiscordToolAnswer {
        let Some((connection, live)) = self.caller_connection(caller, source.as_ref()) else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return DiscordToolAnswer::Unavailable;
        }
        let Some(floor) = self.floor_of(&live) else {
            return DiscordToolAnswer::Unavailable;
        };
        let epochs = live.epochs();
        let line = read::read(
            &connection.adapter,
            &self.refs,
            &live.binding,
            &epochs,
            &floor,
            read::Scope::Parent,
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

    /// `discord_read` of a handle: the newest messages of the parent channel a source reference
    /// names, or of the followed thread a thread reference names. A handle that is neither, or that
    /// the caller's intake does not hold, answers nothing.
    async fn read_handle(
        &self,
        caller: &DiscordCaller,
        handle: &str,
        cursor: Option<String>,
        limit: Option<u8>,
    ) -> DiscordToolAnswer {
        let Some(source) = self.refs.source_of(handle) else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some((_, live)) = self.caller_connection(caller, Some(&source)) else {
            return DiscordToolAnswer::Unavailable;
        };
        let epochs = live.epochs();
        if self
            .refs
            .open(handle, config::RefKind::Source, &live.binding, &epochs)
            .is_ok()
        {
            return self.read_parent(caller, Some(source), cursor, limit).await;
        }
        self.read_thread_messages(caller, handle, cursor.as_deref(), limit)
            .await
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
        let source = cursor
            .as_deref()
            .and_then(|handle| self.refs.source_of(handle));
        self.read_parent(caller, source, cursor, limit).await
    }

    async fn read_view(
        &self,
        caller: &DiscordCaller,
        request: runtime::discord_tools::DiscordReadRequest,
    ) -> DiscordToolAnswer {
        use runtime::discord_tools::DiscordReadRequest as Asked;
        match request {
            Asked::Messages {
                target: None,
                cursor,
                limit,
            } => DiscordToolSink::read(self, caller, cursor, limit).await,
            Asked::Messages {
                target: Some(handle),
                cursor,
                limit,
            } => self.read_handle(caller, &handle, cursor, limit).await,
            Asked::Sources => self.read_sources(caller).await,
            Asked::Overview { thread_ref } => self.read_overview(caller, &thread_ref).await,
            Asked::Candidate { candidate_id } => self.reread_candidate(caller, &candidate_id).await,
        }
    }

    async fn subscribe(
        &self,
        caller: &DiscordCaller,
        thread_ref: String,
        subscribed: bool,
    ) -> DiscordToolAnswer {
        DiscordHost::subscribe(self, caller, &thread_ref, subscribed).await
    }

    async fn delete_message(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
    ) -> DiscordToolAnswer {
        DiscordHost::delete_message(self, caller, message_ref).await
    }

    async fn set_member_role(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
        assigned: bool,
    ) -> DiscordToolAnswer {
        DiscordHost::set_member_role(self, caller, message_ref, assigned).await
    }

    async fn propose_work(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
        shown: DiscordCandidateSource,
    ) -> DiscordToolAnswer {
        let proposed = DiscordHost::propose_work(self, caller, message_ref, shown).await;
        let mut line = json!({"status": proposed.status.as_str()});
        if let Some(candidate) = &proposed.candidate {
            line["candidate_id"] = json!(candidate.as_str());
        }
        DiscordToolAnswer::Json(line.to_string())
    }

    async fn reply(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
        text: String,
    ) -> DiscordToolAnswer {
        let source = self.refs.source_of(&message_ref);
        let Some((connection, live)) = self.caller_connection(caller, source.as_ref()) else {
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

    async fn deliverable_thread_notices(
        &self,
        notices: Vec<storage::discord_notice::DiscordNotice>,
    ) -> Vec<storage::discord_notice::DiscordNotice> {
        self.verify_thread_notices(notices).await
    }

    fn attention_changed(&self) {
        self.status.signal().raise();
    }

    async fn recheck_candidate(
        &self,
        candidate_id: &str,
    ) -> runtime::discord_candidates::CandidateRecheck {
        use runtime::discord_candidates::CandidateRecheck as Told;
        match DiscordHost::recheck_candidate(self, candidate_id).await {
            CandidateRecheck::Eligible => Told::Eligible,
            CandidateRecheck::Gone => Told::Gone,
            CandidateRecheck::Undecided => Told::Undecided,
        }
    }
}

impl DiscordHost {
    /// Delete one message the agent holds a reference of: a human's message of the registered
    /// parent, or of a public thread of it that the owner follows. The bot's own permission
    /// decides, with no approval of the owner, and the attempt is reserved first and counted per
    /// bot and parent channel, the parent's threads together. The intake's `discord_delete_message` reaches it.
    pub async fn delete_message(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
    ) -> DiscordToolAnswer {
        let source = self.refs.source_of(&message_ref);
        let Some((connection, live)) = self.caller_connection(caller, source.as_ref()) else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some(delete) = &connection.delete else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return DiscordToolAnswer::Unavailable;
        }
        let alive = caller.live.clone();
        let status = delete
            .delete(DeleteCall {
                call_id: caller.call_id.clone(),
                message_ref,
                live: Some(Arc::new(move || alive.is_live())),
            })
            .await;
        DiscordToolAnswer::Json(json!({"status": status.as_str()}).to_string())
    }

    /// The owner lifts the stop of the deletions of the connection of `channel`, after looking at
    /// Discord. Only a human through an interface can. `Ok(false)`: nothing was stopped.
    ///
    /// # Errors
    /// [`super::reply::ReplyError`] for an agent, for a channel that has no connection, or for a
    /// ledger that cannot be used.
    pub fn reenable_deletes(
        &self,
        channel: &DiscordId,
        provenance: &Provenance,
    ) -> Result<bool, super::reply::ReplyError> {
        let connection = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .find(|held| held.channel == *channel)
            .cloned()
            .ok_or(super::reply::ReplyError::NoBinding)?;
        let delete = connection
            .delete
            .as_ref()
            .ok_or(super::reply::ReplyError::NoBinding)?;
        let lifted = delete.reenable(provenance)?;
        self.status.signal().raise();
        Ok(lifted)
    }
}

impl DiscordHost {
    /// Give the author of a message the agent holds a reference of the one role the owner chose for
    /// the guild, or take it away (`assigned`). The bot's own permission and rank decide, with no
    /// approval of the owner; the attempt is reserved first and counted per bot and guild, giving
    /// and taking away together. The intake's `discord_set_member_role` reaches it.
    pub async fn set_member_role(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
        assigned: bool,
    ) -> DiscordToolAnswer {
        let source = self.refs.source_of(&message_ref);
        let Some((connection, live)) = self.caller_connection(caller, source.as_ref()) else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some(role) = &connection.role else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return DiscordToolAnswer::Unavailable;
        }
        let alive = caller.live.clone();
        let status = role
            .set_role(RoleCall {
                call_id: caller.call_id.clone(),
                message_ref,
                assigned,
                live: Some(Arc::new(move || alive.is_live())),
            })
            .await;
        DiscordToolAnswer::Json(json!({"status": status.as_str()}).to_string())
    }

    /// Name the message a reference of the agent opens to as work for the lead the owner chose, or
    /// answer that nothing was named. The answer is a fixed state; the candidate is stored before
    /// anything is shown to the lead and one message has one candidate. The intake's `intake_propose_work` reaches it.
    pub async fn propose_work(
        &self,
        caller: &DiscordCaller,
        message_ref: String,
        shown: DiscordCandidateSource,
    ) -> Proposed {
        let source = self.refs.source_of(&message_ref);
        let Some((connection, live)) = self.caller_connection(caller, source.as_ref()) else {
            return Proposed::unavailable();
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return Proposed::unavailable();
        }
        let alive = caller.live.clone();
        connection
            .candidate
            .propose(CandidateCall {
                message_ref,
                project_key: live.resolved.root.to_string_lossy().into_owned(),
                source: shown,
                intake_thread: caller.thread.clone(),
                intake_run_id: caller.run.to_string(),
                live: Some(Arc::new(move || alive.is_live())),
            })
            .await
    }

    /// Read the one post of a candidate again for the intake run that took its terminal outcome
    /// (`declined` or `completed`): the post, shown as `discord_read` shows a message, and a
    /// reference that opens for a reply to it and for nothing else. Any other caller, any
    /// candidate whose terminal word that run has not taken, and anything the host cannot show
    /// now answer `unavailable`. The intake's `discord_read` with a `candidate_id` reaches it.
    pub async fn reread_candidate(
        &self,
        caller: &DiscordCaller,
        candidate_id: &str,
    ) -> DiscordToolAnswer {
        let Ok(Some(post)) = self
            .storage
            .discord_candidate_reread_post(candidate_id.to_owned(), caller.run.to_string())
        else {
            return DiscordToolAnswer::Unavailable;
        };
        let Ok(channel) = DiscordId::try_from(post.channel_id.as_str()) else {
            return DiscordToolAnswer::Unavailable;
        };
        let Some((connection, live)) = self.caller_connection(caller, Some(&channel)) else {
            return DiscordToolAnswer::Unavailable;
        };
        if !self.credential_holds(&connection, &live.binding).await {
            return DiscordToolAnswer::Unavailable;
        }
        let epochs = live.epochs();
        let alive = caller.live.clone();
        let line = connection
            .candidate
            .reread(RereadCall {
                candidate_id: candidate_id.to_owned(),
                intake_run_id: caller.run.to_string(),
                live: Some(Arc::new(move || alive.is_live())),
            })
            .await;
        let unchanged = self
            .current(&live.resolved.name, epochs.generation)
            .is_some_and(|now| now.epochs == epochs)
            && caller.live.is_live();
        match line {
            Some(line) if unchanged => DiscordToolAnswer::Json(line),
            _ => DiscordToolAnswer::Unavailable,
        }
    }

    /// Look at a stored candidate's message again through the connection it was named in: see
    /// [`CandidateService::recheck`]. A candidate whose connection is not held now is undecided.
    pub async fn recheck_candidate(&self, candidate_id: &str) -> CandidateRecheck {
        let post = match self.storage.discord_candidate_post(candidate_id.to_owned()) {
            Ok(Some(post)) => post,
            Ok(None) | Err(_) => {
                let _ = self
                    .storage
                    .retire_discord_candidate(candidate_id.to_owned());
                return CandidateRecheck::Gone;
            }
        };
        let held = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .find(|held| held.channel.as_str() == post.channel_id)
            .cloned();
        match held {
            Some(connection) => connection.candidate.recheck(candidate_id).await,
            None => CandidateRecheck::Undecided,
        }
    }

    /// The owner lifts the stop of the role changes of the bot in the guild of `channel`'s
    /// connection, after looking at Discord. Only a human through an interface can. `Ok(false)`:
    /// nothing was stopped.
    ///
    /// # Errors
    /// [`super::reply::ReplyError`] for an agent, for a channel that has no connection, or for a
    /// ledger that cannot be used.
    pub fn reenable_roles(
        &self,
        channel: &DiscordId,
        provenance: &Provenance,
    ) -> Result<bool, super::reply::ReplyError> {
        let connection = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .find(|held| held.channel == *channel)
            .cloned()
            .ok_or(super::reply::ReplyError::NoBinding)?;
        let role = connection
            .role
            .as_ref()
            .ok_or(super::reply::ReplyError::NoBinding)?;
        let lifted = role.reenable(provenance)?;
        self.status.signal().raise();
        Ok(lifted)
    }
}

/// What the role service asks of the host that holds it.
struct HostRoleLink {
    host: Weak<DiscordHost>,
}

impl RoleLink for HostRoleLink {
    fn rule_channels(&self, guild: &DiscordId, role: &DiscordId) -> Vec<DiscordId> {
        let Some(host) = self.host.upgrade() else {
            return Vec::new();
        };
        let mut channels: Vec<DiscordId> = host
            .live()
            .into_iter()
            .filter(|live| live.binding.guild_id == *guild && live.binding.quiets_role(role))
            .map(|live| live.binding.channel_id)
            .collect();
        channels.sort();
        channels.dedup();
        channels
    }

    fn roles_changed(&self) {
        if let Some(host) = self.host.upgrade() {
            host.role_epoch.fetch_add(1, Ordering::SeqCst);
        }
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
        let (discord, closed) = config::Config::load_discord_state(&self.config_dir)
            .map_err(|_| DiscordObservationFailure::SettingsUnreadable)?;
        let document = SidebarStore::new(self.sidebar.clone())
            .read_unlocked()
            .map_err(|_| DiscordObservationFailure::StateUnreadable)?;
        let ledger = self.epochs.snapshot();
        let facts = Facts {
            discord: &discord,
            now_ms: self.clock.now_ms(),
            closed: &closed,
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
            intake_run: &|run| saved_start_kind(&runtime, run),
            started: &|thread| recorded_starts(&runtime, thread),
            observations: &self.observations,
            names: &self.names,
            reply_pause: &|binding| {
                self.storage
                    .discord_reply_pause(
                        binding.bot_user_id.to_string(),
                        binding.channel_id.to_string(),
                    )
                    .map_err(|_| ())
            },
            delete_pause: &|binding| {
                self.storage
                    .discord_delete_pause(
                        binding.bot_user_id.to_string(),
                        binding.channel_id.to_string(),
                    )
                    .map_err(|_| ())
            },
            role_pause: &|binding| {
                self.storage
                    .discord_role_pause(
                        binding.bot_user_id.to_string(),
                        binding.guild_id.to_string(),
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
            candidates: &|binding| self.waiting_rows(binding),
            lead_wait: &|binding, lead| {
                use runtime::discord_candidates::DiscordLeadWait;
                let Some(key) = project_key_of(binding) else {
                    return DiscordLeadWait::WaitsForOwner;
                };
                match runtime.discord_lead_wait(lead, &key) {
                    DiscordLeadWait::Ready => {
                        let spent = self.storage.discord_candidate_budget(key).is_ok_and(
                            |budget| {
                                budget.presented
                                    >= storage::discord_candidate::DISCORD_CANDIDATE_UNATTENDED_LIMIT
                            },
                        );
                        if spent {
                            DiscordLeadWait::WaitsForOwner
                        } else {
                            DiscordLeadWait::Ready
                        }
                    }
                    other => other,
                }
            },
            intake_stopped: &|binding| runtime.discord_intake_stopped(&binding.intake_thread),
            reply_attempts: &|binding| {
                self.storage
                    .discord_reply_attempts(binding.channel_id.to_string())
                    .unwrap_or_default()
            },
            awaiting_replies: &|name, generation| {
                self.connection(name)
                    .filter(|connection| connection.generation == generation)
                    .map(|connection| connection.reply.awaiting_targets())
                    .unwrap_or_default()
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

    /// The owner lifts one stop of one parent channel of `project`'s binding, after looking at
    /// Discord: the replies of the channel, its deletions, or the role changes of its guild. The
    /// channel must be one the project's own binding holds (matched by canonical root, as the
    /// status is), so a project cannot lift another's stop. Only a caller that checked the
    /// verified local human may call it. `Ok(false)`: nothing was stopped.
    ///
    /// # Errors
    /// `()` when the project has no such channel, the configuration or the sidebar cannot be
    /// read, or the ledger cannot be used.
    fn resume_stop(
        &self,
        project: &ProjectId,
        channel: &str,
        scope: DiscordWriteScope,
    ) -> Result<bool, ()> {
        let document = SidebarStore::new(self.sidebar.clone())
            .read_unlocked()
            .map_err(|_| ())?;
        let root = document
            .sidebar
            .projects
            .iter()
            .find(|record| record.id.to_string() == project.as_str())
            .and_then(|record| canonical(&record.repo_root))
            .ok_or(())?;
        let discord = self.read_config().ok_or(())?;
        let (name, binding) = discord
            .bindings
            .iter()
            .find(|(_, binding)| {
                binding.channel_id.as_str() == channel
                    && canonical(&binding.project_root).as_ref() == Some(&root)
            })
            .ok_or(())?;
        let (bot, guild, now) = (
            binding.bot_user_id.to_string(),
            binding.guild_id.to_string(),
            self.clock.now_ms(),
        );
        let owner = Provenance::human(
            Surface::Desktop,
            ClientId::new("verified-local-settings-resume").expect("a fixed client id"),
        );
        let connection = self.connection(name);
        let lifted = match scope {
            DiscordWriteScope::Replies => match &connection {
                Some(connection) => connection
                    .reply
                    .reenable_auto_reply(&owner)
                    .map_err(|_| ())?,
                None => self
                    .storage
                    .reenable_discord_replies(bot, channel.to_owned())
                    .map_err(|_| ())?,
            },
            DiscordWriteScope::Deletes => {
                match connection.as_ref().and_then(|held| held.delete.as_ref()) {
                    Some(delete) => delete.reenable(&owner).map_err(|_| ())?,
                    None => self
                        .storage
                        .reenable_discord_deletes(bot, channel.to_owned(), now)
                        .map_err(|_| ())?,
                }
            }
            DiscordWriteScope::Roles => {
                match connection.as_ref().and_then(|held| held.role.as_ref()) {
                    Some(role) => role.reenable(&owner).map_err(|_| ())?,
                    None => self
                        .storage
                        .reenable_discord_roles(bot, guild, now)
                        .map_err(|_| ())?,
                }
            }
        };
        self.status.signal().raise();
        Ok(lifted)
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

impl DiscordHost {
    /// Judge `judge` against the stored records of the project at `root`: its record, the
    /// sidebar's threads, the stored thread rows and whether a run was an intake run. `None` when
    /// the project, the sidebar or the runtime cannot be read: nothing is judged then.
    fn with_project_threads<R>(
        &self,
        root: &std::path::Path,
        judge: impl FnOnce(
            &workspace_state::ProjectRecord,
            &std::path::Path,
            &[workspace_state::ThreadRecord],
            &dyn Fn(&str) -> Option<storage::threads::ThreadRow>,
            &dyn Fn(&str) -> StartKind,
            &dyn Fn(&str) -> Option<crate::discord_binding::StartRecords>,
        ) -> R,
    ) -> Option<R> {
        let runtime = self.runtime()?;
        let root = canonical(root)?;
        let document = SidebarStore::new(self.sidebar.clone())
            .read_unlocked()
            .ok()?;
        let project = document
            .sidebar
            .projects
            .iter()
            .find(|project| canonical(&project.repo_root).as_deref() == Some(root.as_path()))?;
        let stored = |thread: &str| {
            runtime
                .with_storage_reader(|db| db.thread(thread))
                .ok()
                .flatten()
                .flatten()
        };
        let intake_run = |run: &str| saved_start_kind(&runtime, run);
        let started = |thread: &str| recorded_starts(&runtime, thread);
        Some(judge(
            project,
            &root,
            &document.sidebar.threads,
            &stored,
            &intake_run,
            &started,
        ))
    }
}

impl StatusSource for DiscordHost {
    fn status(&self, project: &ProjectId) -> ProjectDiscordStatus {
        self.project_status(project)
    }

    fn resume_writes(
        &self,
        project: &ProjectId,
        channel: &str,
        scope: DiscordWriteScope,
    ) -> Result<bool, ()> {
        self.resume_stop(project, channel, scope)
    }

    fn check_threads(
        &self,
        root: &std::path::Path,
        intake: Option<&str>,
        hand_off: Option<(&str, &str)>,
    ) -> Result<(), String> {
        self.with_project_threads(
            root,
            |project, root, threads, stored, intake_run, started| {
                if let Some(thread) = intake {
                    intake_eligibility(thread, project, root, threads, stored, intake_run, started)
                        .map_err(|rejection| {
                            format!("that cannot be the intake thread: {}", rejection.text())
                        })?;
                }
                if let Some((lead, intake)) = hand_off {
                    lead_eligibility(
                        lead, intake, project, root, threads, stored, intake_run, started,
                    )
                    .map_err(|rejection| {
                        format!(
                            "that cannot be the conversation to hand off to: {}",
                            rejection.text()
                        )
                    })?;
                }
                Ok(())
            },
        )
        .unwrap_or_else(|| {
            Err("the project's threads cannot be read now; try again in a moment".to_owned())
        })
    }

    fn hand_off_candidates(&self, root: &std::path::Path, intake: &str) -> Vec<String> {
        self.with_project_threads(
            root,
            |project, root, threads, stored, intake_run, started| {
                threads
                    .iter()
                    .map(|thread| thread.id.to_string())
                    .filter(|id| {
                        lead_eligibility(
                            id, intake, project, root, threads, stored, intake_run, started,
                        )
                        .is_ok()
                    })
                    .collect()
            },
        )
        .unwrap_or_default()
    }

    /// The saved guilds of the project for the owner's screen, from the configuration and the names
    /// the core holds. It only reads: opening the settings records nothing in the ledger, and no
    /// request goes to Discord. The roles are the ones the core last saw, whether or not it is
    /// connected now; the screen decides from the status whether to offer them.
    fn guild_hints(&self, root: &std::path::Path) -> Vec<DiscordGuildHint> {
        let Some(discord) = self.read_config() else {
            return Vec::new();
        };
        let root = canonical(root);
        let mut hints: Vec<DiscordGuildHint> = Vec::new();
        for binding in discord.bindings.values() {
            let mine = root.is_some() && canonical(&binding.project_root) == root;
            let guild = binding.guild_id.to_string();
            if !mine {
                continue;
            }
            if hints.iter().all(|hint| hint.guild_id != guild) {
                hints.push(DiscordGuildHint {
                    guild_name: self.names.guild(&binding.guild_id),
                    guild_id: guild.clone(),
                    shared: false,
                    channels: Vec::new(),
                    roles: self
                        .names
                        .roles(&binding.guild_id)
                        .into_iter()
                        .map(|role| DiscordRoleChoice {
                            role_id: role.id.to_string(),
                            name: role.name,
                            color: role.color,
                            powerful: role.powerful,
                        })
                        .collect(),
                });
            }
            if let Some(hint) = hints.iter_mut().find(|hint| hint.guild_id == guild) {
                hint.channels.push(DiscordChannelHint {
                    channel_id: binding.channel_id.to_string(),
                    name: self.names.channel(&binding.channel_id),
                });
            }
        }
        for binding in discord.bindings.values() {
            if root.is_some() && canonical(&binding.project_root) != root {
                let guild = binding.guild_id.to_string();
                if let Some(hint) = hints.iter_mut().find(|hint| hint.guild_id == guild) {
                    hint.shared = true;
                }
            }
        }
        hints
    }
}

/// How the run saved under `run` began, by its live or saved purpose: what judges a run no
/// start record names. Anything unreadable is ordinary.
pub(crate) fn saved_start_kind(runtime: &runtime::AgentRuntime, run: &str) -> StartKind {
    match runtime.saved_intake_kind(run) {
        Some(runtime::IntakeKind::Discord) => StartKind::DiscordIntake,
        Some(runtime::IntakeKind::Github) => StartKind::GithubIntake,
        None => StartKind::Ordinary,
    }
}

/// The roots recorded for `thread` when each began, with how each began. No store records
/// none; `None` when the record cannot be read.
pub(crate) fn recorded_starts(
    runtime: &runtime::AgentRuntime,
    thread: &str,
) -> Option<crate::discord_binding::StartRecords> {
    match runtime.with_storage_reader(|db| db.thread_root_starts(thread)) {
        Ok(starts) => Some(
            starts
                .unwrap_or_default()
                .into_iter()
                .map(|start| {
                    let kind = start.kind();
                    (start.run_id, kind)
                })
                .collect(),
        ),
        Err(_) => None,
    }
}

/// The key the candidate ledger holds a binding's project under: its canonical root.
fn project_key_of(binding: &DiscordBinding) -> Option<String> {
    crate::discord_binding::canonical(&binding.project_root)
        .map(|root| root.to_string_lossy().into_owned())
}

/// Take `host` out of the registry of the directory's hosts, as a core that went away is: what
/// a test of a restart needs when something still holds the old host.
#[cfg(test)]
pub(super) fn forget_host_for_test(dir: &std::path::Path, host: &Arc<DiscordHost>) {
    save_observers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(registered, weak)| {
            registered != dir || !std::ptr::eq(weak.as_ptr(), Arc::as_ptr(host))
        });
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

pub(super) fn hosts_of(dir: &std::path::Path) -> Vec<Arc<DiscordHost>> {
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
            tracing::warn!(
                %error,
                recovery = error.recovery(),
                "Discord is unavailable for this start: its epoch ledger cannot be used"
            );
            return None;
        }
    };
    runtime.declare_discord_intake(authority_of(&host));
    runtime.declare_discord_tools(host.clone());
    // The owner can choose a lead now (`lead_thread`): a `send` that answers a candidate is the
    // candidate route's (ADR 0049, P5).
    runtime.declare_discord_candidate_outcomes();
    let weak = Arc::downgrade(&host);
    runtime.set_discord_lead_check(Arc::new(move |project_key, intake_thread| {
        match weak.upgrade() {
            Some(host) => host.lead_now(project_key, intake_thread),
            None => runtime::discord_candidates::DiscordLead::Unknown,
        }
    }));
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
                generation: live.resolved.intake,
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

/// The routes the configuration implies: the lead of every intake it holds (enabled or not), and the
/// intakes that must not be taken for removed because their path cannot be identified now.
/// An intake: its project and its thread.
type IntakeKey = (String, String);

fn routes_of(
    discord: &DiscordConfig,
) -> (
    std::collections::BTreeMap<IntakeKey, Option<String>>,
    std::collections::BTreeSet<IntakeKey>,
) {
    let mut wanted = std::collections::BTreeMap::new();
    let mut kept = std::collections::BTreeSet::new();
    for binding in discord.bindings.values() {
        let thread = binding.intake_thread.clone();
        match crate::discord_binding::canonical(&binding.project_root) {
            Some(root) => {
                let key = (root.to_string_lossy().into_owned(), thread);
                let lead = lead_of(discord, &key.0, &key.1);
                wanted.insert(key, lead);
            }
            None => {
                kept.insert((binding.project_root.to_string_lossy().into_owned(), thread));
            }
        }
    }
    (wanted, kept)
}

/// The lead the configuration names for the intake of `project_key` and `intake_thread`: the one
/// lead the bindings of that intake agree on. No binding, no lead, or bindings that disagree: none.
fn lead_of(discord: &DiscordConfig, project_key: &str, intake_thread: &str) -> Option<String> {
    let mut leads = discord
        .bindings
        .values()
        .filter(|binding| {
            binding.intake_thread == intake_thread
                && crate::discord_binding::canonical(&binding.project_root)
                    .is_some_and(|root| root.to_string_lossy() == project_key)
        })
        .map(|binding| binding.lead_thread.clone());
    let first = leads.next()?;
    leads.all(|lead| lead == first).then_some(first).flatten()
}
