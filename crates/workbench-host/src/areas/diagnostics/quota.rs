//! One lazy, non-counted supervisor per core. Fetch futures are polled here,
//! not spawned per connection or profile. Nothing holds a host/settings lock
//! across a fetch. Generation checks also protect against late old-account data.
use super::super::AreaTasks;
use crate::bootstrap::restart::{HostRestartGate, HostRestartPhase};
use config::{CredentialRefConfig, ProviderProfileConfig, ProviderTypeConfig};
use futures_util::{
    FutureExt, StreamExt,
    future::{AbortHandle, Abortable, BoxFuture},
    stream::FuturesUnordered,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};
use workbench_protocol::namespaces::diagnostics::*;

mod adapter;
mod routing;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;

pub use routing::QuotaBasis;
use routing::{Rules, Verdict};

/// A successful reading: the windows to show, and what a stop rule may judge on, which an
/// adapter builds from the whole response before the shown windows are cut down.
#[derive(Debug, Clone, Default)]
pub struct Fetched {
    pub windows: Vec<QuotaWindow>,
    pub basis: QuotaBasis,
}

impl From<Vec<QuotaWindow>> for Fetched {
    fn from(windows: Vec<QuotaWindow>) -> Self {
        Self {
            windows,
            basis: QuotaBasis::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Profile {
    pub name: String,
    pub kind: QuotaProvider,
    pub base_url: String,
    pub credential: CredentialRefConfig,
    /// OpenRouter only: the Management key, which reads the account balance. Naming, changing or
    /// dropping it makes a different source.
    pub management_credential: Option<CredentialRefConfig>,
    /// The applied stop rules. Changing them never changes what is fetched.
    pub rules: Rules,
    /// Whether the status bar shows this profile (its saved Show quota setting).
    pub status_bar: bool,
}

impl Profile {
    /// Whether both read the same account from the same place. Only then may one entry go on
    /// serving the other: its backend, its reading and its generation.
    fn same_source(&self, other: &Self) -> bool {
        self.name == other.name
            && self.kind == other.kind
            && self.base_url == other.base_url
            && self.credential == other.credential
            && self.management_credential == other.management_credential
    }
}

/// The stop rules the runtime applied, which the supervisor reads and to which it hands back
/// the profiles it judged stopped. `ProviderCapacity` is the one implementation of the core.
pub(super) trait AppliedRules: Send + Sync {
    fn read(&self) -> (u64, BTreeMap<String, Arc<ProviderProfileConfig>>);
    fn replace(&self, version: u64, stopped: BTreeMap<String, String>) -> bool;
    fn subscribe(&self) -> watch::Receiver<u64>;
    /// How many new runs each profile holds back by its stop now.
    fn waiting(&self) -> BTreeMap<String, usize>;
    fn subscribe_waiting(&self) -> watch::Receiver<u64>;
}

impl AppliedRules for runtime::ProviderCapacity {
    fn read(&self) -> (u64, BTreeMap<String, Arc<ProviderProfileConfig>>) {
        self.applied_stop_profiles()
    }
    fn replace(&self, version: u64, stopped: BTreeMap<String, String>) -> bool {
        self.replace_quota_stops(version, stopped)
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        self.subscribe_applied()
    }
    fn waiting(&self) -> BTreeMap<String, usize> {
        self.quota_waiting()
    }
    fn subscribe_waiting(&self) -> watch::Receiver<u64> {
        self.subscribe_quota_waiting()
    }
}

/// Share the existing setting contract for both acquisition and display.
fn quota_enabled(profile: &ProviderProfileConfig) -> bool {
    profile.show_quota_enabled()
}

/// The profile a quota reading is fetched for, when the type has one and the name can travel.
fn quota_profile(name: &str, p: &ProviderProfileConfig, status_bar: bool) -> Option<Profile> {
    let kind = match p.provider_type {
        ProviderTypeConfig::OpenAiCodex => QuotaProvider::Codex,
        ProviderTypeConfig::AnthropicSubscription => QuotaProvider::Claude,
        ProviderTypeConfig::Cursor => QuotaProvider::Cursor,
        ProviderTypeConfig::KimiSubscription => QuotaProvider::Kimi,
        ProviderTypeConfig::OpenCodeGo => QuotaProvider::OpencodeGo,
        ProviderTypeConfig::Neuralwatt => QuotaProvider::Neuralwatt,
        ProviderTypeConfig::Openrouter => QuotaProvider::Openrouter,
        _ => return None,
    };
    if name.is_empty()
        || name.len() > workbench_protocol::limits::MAX_NAME_BYTES
        || name.chars().any(char::is_control)
    {
        return None;
    }
    Some(Profile {
        name: name.to_owned(),
        kind,
        base_url: p.base_url.clone(),
        credential: p.credential.clone(),
        management_credential: p.management_credential.clone(),
        rules: Rules::default(),
        status_bar,
    })
}

/// The profiles the saved settings show in the status bar, in name order. They carry no rule:
/// only the rules the runtime applied do.
pub(super) fn profiles(config: &config::Config) -> Vec<Profile> {
    config
        .providers
        .iter()
        .filter(|(_, p)| quota_enabled(p))
        .filter_map(|(name, p)| quota_profile(name, p, true))
        .collect()
}

/// What to fetch: first the profiles with an applied stop rule (name order), then the shown
/// ones that have none (name order), cut at [`MAX_PROVIDER_QUOTAS`] once. A profile in both is
/// one entry that reads what the applied configuration says and is shown if the saved one shows
/// it, so saving settings can never push a profile that judges new runs out of the list.
fn assemble(
    display: &[Profile],
    applied: &BTreeMap<String, Arc<ProviderProfileConfig>>,
) -> Vec<Profile> {
    let judged = applied
        .iter()
        .filter(|(_, p)| p.quota_supported())
        .filter_map(|(name, p)| {
            let status_bar = display.iter().any(|shown| &shown.name == name);
            let mut profile = quota_profile(name, p, status_bar)?;
            profile.rules = Rules::of(p);
            Some(profile)
        });
    let judged: Vec<Profile> = judged.collect();
    let shown_only = display
        .iter()
        .filter(|shown| !judged.iter().any(|profile| profile.name == shown.name))
        .cloned();
    judged
        .iter()
        .cloned()
        .chain(shown_only)
        .take(MAX_PROVIDER_QUOTAS)
        .collect()
}

#[async_trait::async_trait]
pub(super) trait Backend: Send {
    async fn fetch(&mut self) -> Result<Fetched, QuotaIssue>;
    /// Codex delegates to its native poll_interval (including backoff).
    fn interval(&self, failures: u32) -> Duration {
        Duration::from_secs(60)
            .saturating_mul(2_u32.saturating_pow(failures.min(4)))
            .min(Duration::from_secs(600))
    }
}
pub(super) type Fetch = Arc<dyn Fn(&Profile) -> Result<Box<dyn Backend>, QuotaIssue> + Send + Sync>;
pub(super) type Load = Arc<dyn Fn() -> Option<Vec<Profile>> + Send + Sync>;

#[derive(Default)]
pub(super) struct Quotas {
    snapshot: Arc<Mutex<ProviderQuotas>>,
    start: Arc<Notify>,
}
struct Entry {
    profile: Profile,
    generation: u64,
    backend: Option<Box<dyn Backend>>,
    cancel: Option<AbortHandle>,
    due: Instant,
    failures: u32,
    view: ProviderQuota,
    basis: QuotaBasis,
}
type Finished = (String, u64, Box<dyn Backend>, Result<Fetched, QuotaIssue>);

pub(super) struct Parts {
    pub tasks: AreaTasks,
    pub announce: Arc<dyn Fn() + Send + Sync>,
    pub initial: Vec<Profile>,
    pub rules: Option<Arc<dyn AppliedRules>>,
    pub changed: watch::Receiver<u64>,
    pub load: Load,
    pub fetch: Fetch,
    pub gate: HostRestartGate,
}

impl Quotas {
    pub(super) fn new(parts: Parts) -> Result<Self, super::super::SpawnError> {
        let Parts {
            tasks,
            announce,
            initial,
            rules,
            changed,
            load,
            fetch,
            gate,
        } = parts;
        let service = Self::default();
        let mut supervisor = Supervisor {
            snapshot: service.snapshot.clone(),
            announce,
            fetch,
            entries: BTreeMap::new(),
            pending: FuturesUnordered::new(),
            generation: 0,
            display: initial,
            rules,
        };
        supervisor.publish();
        let start = service.start.clone();
        tasks.spawn("provider-quota-supervisor", move |mut stop| async move {
            let mut changed = changed;
            let mut restart = gate.subscribe();
            let mut rules_changed = supervisor.rules.as_ref().map(|rules| rules.subscribe());
            let mut waiting_changed = supervisor.rules.as_ref().map(|rules| rules.subscribe_waiting());
            let mut active = false;
            loop {
                if gate.phase() != HostRestartPhase::Open {
                    supervisor.pending.clear();
                    for entry in supervisor.entries.values_mut() {
                        if let Some(cancel) = entry.cancel.take() { cancel.abort(); }
                        entry.due = Instant::now();
                    }
                    tokio::select! {
                        _ = stop.stopped() => break,
                        _ = restart.changed() => continue,
                    }
                }
                // A profile that judges new runs is read without anyone asking for the display.
                active = active || supervisor.judges();
                if active { supervisor.schedule(); }
                let due = supervisor.entries.values().filter(|e| e.cancel.is_none()).map(|e| e.due).min();
                tokio::select! {
                    biased;
                    _ = stop.stopped() => break,
                    _ = restart.changed() => {},
                    result = changed.changed() => {
                        if result.is_err() { break; }
                        let load = load.clone();
                        // ConfigStore owns composition. File I/O is not under the host mutex.
                        let loaded = tokio::task::spawn_blocking(move || load()).await;
                        if let Ok(Some(profiles)) = loaded {
                            supervisor.display = profiles;
                            supervisor.publish();
                        }
                    },
                    result = async {
                        match rules_changed.as_mut() {
                            Some(receiver) => receiver.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if result.is_err() { rules_changed = None; } else { supervisor.publish(); }
                    },
                    result = async {
                        match waiting_changed.as_mut() {
                            Some(receiver) => receiver.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if result.is_err() { waiting_changed = None; } else { supervisor.publish(); }
                    },
                    _ = start.notified(), if !active => { active = true; },
                    Some(result) = supervisor.pending.next(), if !supervisor.pending.is_empty() => {
                        if let Ok(done) = result { supervisor.accept(done); }
                    },
                    _ = async { if let Some(due) = due { tokio::time::sleep_until(due).await } else { std::future::pending::<()>().await } }, if active => {},
                }
            }
            // Dropping the futures cancels network I/O. No detached workers survive.
            Ok(())
        })?;
        Ok(service)
    }
    pub(super) fn get(&self) -> ProviderQuotas {
        self.start.notify_one();
        self.snapshot()
    }
    pub(super) fn snapshot(&self) -> ProviderQuotas {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
struct Supervisor {
    snapshot: Arc<Mutex<ProviderQuotas>>,
    announce: Arc<dyn Fn() + Send + Sync>,
    fetch: Fetch,
    entries: BTreeMap<String, Entry>,
    pending: FuturesUnordered<BoxFuture<'static, Result<Finished, futures_util::future::Aborted>>>,
    generation: u64,
    /// The profiles the saved settings show, which the supervisor does not interpret.
    display: Vec<Profile>,
    rules: Option<Arc<dyn AppliedRules>>,
}
impl Supervisor {
    /// Whether any entry has an applied stop rule.
    fn judges(&self) -> bool {
        self.entries
            .values()
            .any(|entry| !entry.profile.rules.is_empty())
    }
    /// Publishes the readings with the verdicts of the rules the runtime has applied, and only
    /// of those: a verdict judged on rules that were replaced meanwhile is thrown away and made
    /// again, so neither the runtime nor a client ever sees one that was not adopted.
    fn publish(&mut self) {
        let verdicts = loop {
            let (version, applied) = match &self.rules {
                Some(rules) => rules.read(),
                None => (0, BTreeMap::new()),
            };
            self.configure(assemble(&self.display, &applied));
            let verdicts: BTreeMap<String, Verdict> = self
                .entries
                .iter()
                .filter_map(|(name, entry)| {
                    Some((
                        name.clone(),
                        routing::judge(&entry.view, &entry.basis, &entry.profile.rules)?,
                    ))
                })
                .collect();
            let stopped = verdicts
                .iter()
                .filter_map(|(name, verdict)| Some((name.clone(), verdict.stop_reason.clone()?)))
                .collect();
            if self
                .rules
                .as_ref()
                .is_none_or(|rules| rules.replace(version, stopped))
            {
                break verdicts;
            }
        };
        let waiting = self
            .rules
            .as_ref()
            .map(|rules| rules.waiting())
            .unwrap_or_default();
        let profiles = self
            .entries
            .iter()
            .map(|(name, entry)| ProviderQuota {
                hidden_from_status_bar: !entry.profile.status_bar,
                routing: verdicts.get(name).map(|verdict| QuotaRouting {
                    waiting: waiting
                        .get(name)
                        .map_or(0, |count| u32::try_from(*count).unwrap_or(u32::MAX)),
                    ..verdict.routing.clone()
                }),
                ..entry.view.clone()
            })
            .collect();
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ProviderQuotas { profiles };
        (self.announce)();
    }
    /// Makes the entries the profiles `next` names. An entry that reads the same account from
    /// the same place stays, with its reading; only its rules and its place in the status bar
    /// follow `next`.
    fn configure(&mut self, profiles: Vec<Profile>) {
        let next: BTreeMap<_, _> = profiles.into_iter().map(|p| (p.name.clone(), p)).collect();
        self.entries.retain(|name, entry| {
            let keep = next
                .get(name)
                .is_some_and(|profile| profile.same_source(&entry.profile));
            if !keep && let Some(cancel) = &entry.cancel {
                cancel.abort();
            }
            keep
        });
        for (name, profile) in next {
            if let Some(entry) = self.entries.get_mut(&name) {
                entry.profile.rules = profile.rules;
                entry.profile.status_bar = profile.status_bar;
                continue;
            }
            self.generation = self.generation.wrapping_add(1);
            self.entries.insert(
                name.clone(),
                Entry {
                    view: ProviderQuota {
                        profile: name,
                        provider: profile.kind,
                        state: QuotaState::Loading,
                        fetched_at_ms: None,
                        windows: vec![],
                        issue: None,
                        hidden_from_status_bar: false,
                        routing: None,
                    },
                    profile,
                    generation: self.generation,
                    backend: None,
                    cancel: None,
                    due: Instant::now(),
                    failures: 0,
                    basis: QuotaBasis::default(),
                },
            );
        }
    }
    fn schedule(&mut self) {
        let mut changed = false;
        for (name, entry) in &mut self.entries {
            if entry.cancel.is_some() || entry.due > Instant::now() {
                continue;
            }
            let backend = entry
                .backend
                .take()
                .map(Ok)
                .unwrap_or_else(|| (self.fetch)(&entry.profile));
            let mut backend = match backend {
                Ok(backend) => backend,
                Err(issue) => {
                    failure(entry, issue);
                    entry.due = Instant::now()
                        + Duration::from_secs(60)
                            .saturating_mul(2_u32.saturating_pow(entry.failures.min(4)))
                            .min(Duration::from_secs(600));
                    changed = true;
                    continue;
                }
            };
            let name = name.clone();
            let generation = entry.generation;
            let (cancel, registration) = AbortHandle::new_pair();
            entry.cancel = Some(cancel);
            self.pending.push(
                Abortable::new(
                    async move {
                        let result = backend.fetch().await;
                        (name, generation, backend, result)
                    },
                    registration,
                )
                .boxed(),
            );
        }
        if changed {
            self.publish();
        }
    }
    fn accept(&mut self, (name, generation, backend, result): Finished) {
        let Some(entry) = self
            .entries
            .get_mut(&name)
            .filter(|e| e.generation == generation)
        else {
            return;
        };
        entry.cancel = None;
        match result {
            Ok(fetched) => {
                entry.view.windows = fetched
                    .windows
                    .into_iter()
                    .take(MAX_QUOTA_WINDOWS)
                    .collect();
                entry.basis = fetched.basis;
                entry.view.fetched_at_ms = Some(super::now_ns().max(0) as u64 / 1_000_000);
                entry.view.issue = None;
                entry.view.state = QuotaState::Ready;
                entry.failures = 0;
            }
            Err(issue) => failure(entry, issue),
        }
        entry.due = Instant::now() + backend.interval(entry.failures);
        entry.backend = Some(backend);
        self.publish();
    }
}
fn failure(entry: &mut Entry, issue: QuotaIssue) {
    entry.basis = QuotaBasis::default();
    entry.failures = entry.failures.saturating_add(1);
    entry.view.issue = Some(issue);
    entry.view.state = if entry.view.fetched_at_ms.is_some() {
        QuotaState::Stale
    } else {
        QuotaState::Unavailable
    };
}

pub(super) fn production(store: Arc<dyn sandbox::CredentialStore>) -> Fetch {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(fetch) = test_support::injected() {
        return fetch;
    }
    Arc::new(move |profile| adapter::create(profile, store.clone()))
}
