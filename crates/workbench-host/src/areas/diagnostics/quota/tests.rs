use super::*;
use tokio::sync::{mpsc, oneshot};
type Answer = oneshot::Sender<Result<Fetched, QuotaIssue>>;
#[derive(Debug)]
struct Call {
    profile: Profile,
    answer: Answer,
}
struct Fake {
    profile: Profile,
    calls: mpsc::UnboundedSender<Call>,
    drops: mpsc::UnboundedSender<()>,
}
struct Dropped(mpsc::UnboundedSender<()>);
impl Drop for Dropped {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}
#[async_trait::async_trait]
impl Backend for Fake {
    async fn fetch(&mut self) -> Result<Fetched, QuotaIssue> {
        let _drop = Dropped(self.drops.clone());
        let (answer, result) = oneshot::channel();
        self.calls
            .send(Call {
                profile: self.profile.clone(),
                answer,
            })
            .unwrap();
        result.await.unwrap()
    }
}
#[test]
fn eligible_profiles_follow_the_existing_quota_switch() {
    let mut config = config::Config::default();
    for kind in [
        ProviderTypeConfig::OpenAiCodex,
        ProviderTypeConfig::AnthropicSubscription,
        ProviderTypeConfig::Cursor,
        ProviderTypeConfig::KimiSubscription,
        ProviderTypeConfig::OpenCodeGo,
        ProviderTypeConfig::Neuralwatt,
        ProviderTypeConfig::OpenAi,
    ] {
        for enabled in [None, Some(false), Some(true)] {
            config.providers.insert(
                "work".into(),
                ProviderProfileConfig {
                    provider_type: kind,
                    show_quota: enabled,
                    backend: (kind == ProviderTypeConfig::AnthropicSubscription)
                        .then_some(config::ProviderBackendConfig::Native),
                    ..Default::default()
                },
            );
            assert_eq!(
                profiles(&config).len(),
                usize::from(kind != ProviderTypeConfig::OpenAi && enabled != Some(false))
            );
        }
    }
}
fn profile(account: &str) -> Profile {
    Profile {
        rules: Default::default(),
        management_credential: None,
        status_bar: true,
        name: "work".into(),
        kind: QuotaProvider::Codex,
        base_url: "https://unused.invalid".into(),
        credential: CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: account.into(),
        },
    }
}
struct World {
    service: Quotas,
    tasks: AreaTasks,
    calls: mpsc::UnboundedReceiver<Call>,
    events: mpsc::UnboundedReceiver<()>,
    drops: mpsc::UnboundedReceiver<()>,
    config: Arc<Mutex<Vec<Profile>>>,
    changed: watch::Sender<u64>,
    gate: HostRestartGate,
}
fn world() -> World {
    world_with(vec![profile("first")], None)
}
fn world_with(initial: Vec<Profile>, rules: Option<Arc<dyn AppliedRules>>) -> World {
    let tasks = AreaTasks::new(tokio::runtime::Handle::current());
    let (calls, received) = mpsc::unbounded_channel();
    let (events, announced) = mpsc::unbounded_channel();
    let (drops, dropped) = mpsc::unbounded_channel();
    let config = Arc::new(Mutex::new(initial));
    let load = config.clone();
    let (changed, updates) = watch::channel(0);
    let gate = HostRestartGate::default();
    let service = Quotas::new(Parts {
        rules,
        tasks: tasks.clone(),
        announce: Arc::new(move || {
            let _ = events.send(());
        }),
        initial: config.lock().unwrap().clone(),
        changed: updates,
        load: Arc::new(move || Some(load.lock().unwrap().clone())),
        fetch: Arc::new(move |p| {
            Ok(Box::new(Fake {
                profile: p.clone(),
                calls: calls.clone(),
                drops: drops.clone(),
            }))
        }),
        gate: gate.clone(),
    })
    .unwrap();
    World {
        service,
        tasks,
        calls: received,
        events: announced,
        drops: dropped,
        config,
        changed,
        gate,
    }
}
fn network() -> QuotaIssue {
    QuotaIssue {
        code: QuotaIssueCode::Network,
        http_status: None,
    }
}
fn windows() -> Vec<QuotaWindow> {
    vec![QuotaWindow {
        id: "primary".into(),
        label: "5h".into(),
        remaining_basis_points: Some(7500),
        resets_at_ms: None,
        duration_seconds: Some(18000),
        usage_label: None,
    }]
}
impl World {
    async fn event(&mut self) {
        self.events.recv().await.unwrap();
    }
    async fn change(&mut self, profiles: Vec<Profile>) {
        *self.config.lock().unwrap() = profiles;
        self.changed.send_modify(|n| *n += 1);
        self.event().await;
    }
}
#[tokio::test(start_paused = true)]
async fn no_query_means_no_fetch_and_the_supervisor_is_not_counted() {
    let mut w = world();
    w.event().await;
    assert!(!w.tasks.busy());
    tokio::time::advance(Duration::from_secs(600)).await;
    w.tasks.shutdown().await.unwrap();
    assert!(w.calls.try_recv().is_err());
}
#[tokio::test(start_paused = true)]
async fn two_clients_share_one_fetch_and_normal_period_is_sixty_seconds() {
    let mut w = world();
    w.event().await;
    assert_eq!(w.service.get().profiles[0].state, QuotaState::Loading);
    w.service.get();
    let call = w.calls.recv().await.unwrap();
    assert!(w.calls.try_recv().is_err());
    call.answer.send(Ok(windows().into())).unwrap();
    w.event().await;
    assert_eq!(w.service.snapshot().profiles[0].state, QuotaState::Ready);
    let accepted = Instant::now();
    let call = w.calls.recv().await.unwrap(); // virtual time advances to the deadline
    assert_eq!(Instant::now() - accepted, Duration::from_secs(60));
    call.answer.send(Err(network())).unwrap();
    w.event().await;
    let snapshot = w.service.snapshot();
    assert_eq!(snapshot.profiles[0].state, QuotaState::Stale);
    assert_eq!(snapshot.profiles[0].windows, windows());
    assert!(!w.tasks.busy());
    w.tasks.shutdown().await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn initial_failure_backoff_caps_at_six_hundred_and_success_recovers() {
    let mut w = world();
    w.event().await;
    w.service.get();
    w.calls
        .recv()
        .await
        .unwrap()
        .answer
        .send(Err(network()))
        .unwrap();
    w.event().await;
    assert_eq!(
        w.service.snapshot().profiles[0].state,
        QuotaState::Unavailable
    );
    for seconds in [120, 240, 480, 600, 600] {
        let accepted = Instant::now();
        let call = w.calls.recv().await.unwrap();
        assert_eq!(Instant::now() - accepted, Duration::from_secs(seconds));
        call.answer.send(Err(network())).unwrap();
        w.event().await;
    }
    w.calls
        .recv()
        .await
        .unwrap()
        .answer
        .send(Ok(windows().into()))
        .unwrap();
    w.event().await;
    assert_eq!(w.service.snapshot().profiles[0].state, QuotaState::Ready);
    let accepted = Instant::now();
    let _held = w.calls.recv().await.unwrap();
    assert_eq!(Instant::now() - accepted, Duration::from_secs(60));
    w.tasks.shutdown().await.unwrap();
    // Cancellation completed without waiting for a network answer.
}
#[tokio::test(start_paused = true)]
async fn off_cancels_inflight_on_restarts_and_account_change_cannot_publish_old_data() {
    let mut w = world();
    w.event().await;
    w.service.get();
    let old = w.calls.recv().await.unwrap();
    w.change(vec![]).await; // Off/deletion converge to the same eligible-profile list.
    assert!(w.service.snapshot().profiles.is_empty());
    w.drops.recv().await.unwrap();
    assert!(old.answer.send(Ok(windows().into())).is_err());
    assert!(w.calls.try_recv().is_err());
    w.change(vec![profile("first")]).await;
    let old = w.calls.recv().await.unwrap();
    w.change(vec![profile("second")]).await;
    w.drops.recv().await.unwrap();
    assert!(old.answer.send(Ok(windows().into())).is_err());
    let new = w.calls.recv().await.unwrap();
    assert_eq!(new.profile.credential, profile("second").credential);
    assert_eq!(w.service.snapshot().profiles[0].state, QuotaState::Loading);
    new.answer.send(Ok(vec![].into())).unwrap();
    w.event().await;
    assert!(w.service.snapshot().profiles[0].windows.is_empty());
    w.tasks.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restart_gate_cancels_pending_fetch_and_reopens_without_another_query() {
    let mut w = world();
    w.event().await;
    w.service.get();
    let old = w.calls.recv().await.unwrap();
    assert!(w.gate.transition(1, HostRestartPhase::Sealing));
    w.drops.recv().await.unwrap();
    assert!(old.answer.send(Ok(windows().into())).is_err());
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(w.calls.try_recv().is_err());
    assert!(w.gate.transition(1, HostRestartPhase::Open));
    let resumed = w.calls.recv().await.unwrap();
    resumed.answer.send(Ok(windows().into())).unwrap();
    w.event().await;
    assert_eq!(w.service.snapshot().profiles[0].state, QuotaState::Ready);
    w.tasks.shutdown().await.unwrap();
}
#[test]
fn hosted_gateway_profiles_keep_their_own_quota_kind_and_defaults() {
    let mut config = config::Config::default();
    for (name, kind, expected) in [
        (
            "go",
            ProviderTypeConfig::OpenCodeGo,
            QuotaProvider::OpencodeGo,
        ),
        (
            "nw",
            ProviderTypeConfig::Neuralwatt,
            QuotaProvider::Neuralwatt,
        ),
    ] {
        config.providers.insert(
            name.into(),
            ProviderProfileConfig {
                provider_type: kind,
                base_url: format!("https://{name}.example.test"),
                ..Default::default()
            },
        );
        let listed = profiles(&config);
        let profile = listed.iter().find(|p| p.name == name).unwrap();
        assert_eq!(profile.kind, expected);
        assert_eq!(profile.base_url, format!("https://{name}.example.test"));
    }
    assert_eq!(
        serde_json::to_value([QuotaProvider::OpencodeGo, QuotaProvider::Neuralwatt]).unwrap(),
        serde_json::json!(["opencode_go", "neuralwatt"])
    );
}

// Given: a Claude subscription profile that names no backend (its new runs use the SDK)
// When: the quota profiles are listed
// Then: it is not queried (that would use the native credentials), with the switch on or off
#[test]
fn a_claude_profile_on_the_sdk_default_is_not_queried() {
    let mut config = config::Config::default();
    for enabled in [None, Some(true), Some(false)] {
        config.providers.insert(
            "work".into(),
            ProviderProfileConfig {
                provider_type: ProviderTypeConfig::AnthropicSubscription,
                show_quota: enabled,
                ..Default::default()
            },
        );
        assert!(profiles(&config).is_empty());
    }
}

/// The runtime's applied stop rules, as the supervisor sees them.
struct FakeRules {
    state: Mutex<FakeState>,
    updates: watch::Sender<u64>,
    /// Applied by the next `replace`, which then fails: a reload that lands during a judgment.
    reload: Mutex<Option<BTreeMap<String, Arc<ProviderProfileConfig>>>>,
    /// The runs held back per profile, and the signal the runtime gives when it changes.
    waiting: Mutex<BTreeMap<String, usize>>,
    waiting_updates: watch::Sender<u64>,
}
#[derive(Default)]
struct FakeState {
    version: u64,
    applied: BTreeMap<String, Arc<ProviderProfileConfig>>,
    stopped: BTreeMap<String, String>,
    /// Every set of stops the runtime accepted.
    adopted: Vec<BTreeMap<String, String>>,
}
impl FakeRules {
    fn new(applied: BTreeMap<String, Arc<ProviderProfileConfig>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                version: 1,
                applied,
                ..Default::default()
            }),
            updates: watch::channel(1).0,
            reload: Mutex::new(None),
            waiting: Mutex::new(BTreeMap::new()),
            waiting_updates: watch::channel(0).0,
        })
    }
    fn apply(&self, applied: BTreeMap<String, Arc<ProviderProfileConfig>>) {
        let mut state = self.state.lock().unwrap();
        state.version += 1;
        let kept: BTreeMap<_, _> = std::mem::take(&mut state.stopped)
            .into_iter()
            .filter(|(name, _)| state.applied.get(name) == applied.get(name))
            .collect();
        state.stopped = kept;
        state.applied = applied;
        let version = state.version;
        drop(state);
        self.updates.send_replace(version);
    }
    fn stopped(&self) -> BTreeMap<String, String> {
        self.state.lock().unwrap().stopped.clone()
    }
    fn hold(&self, profile: &str, count: usize) {
        let mut waiting = self.waiting.lock().unwrap();
        if count == 0 {
            waiting.remove(profile);
        } else {
            waiting.insert(profile.to_owned(), count);
        }
        drop(waiting);
        self.waiting_updates.send_modify(|n| *n += 1);
    }
}
impl AppliedRules for FakeRules {
    fn read(&self) -> (u64, BTreeMap<String, Arc<ProviderProfileConfig>>) {
        let state = self.state.lock().unwrap();
        (state.version, state.applied.clone())
    }
    fn replace(&self, version: u64, stopped: BTreeMap<String, String>) -> bool {
        if let Some(next) = self.reload.lock().unwrap().take() {
            self.apply(next);
            return false;
        }
        let mut state = self.state.lock().unwrap();
        if state.version != version {
            return false;
        }
        let applied = state.applied.clone();
        let stopped: BTreeMap<_, _> = stopped
            .into_iter()
            .filter(|(name, _)| applied.contains_key(name))
            .collect();
        state.adopted.push(stopped.clone());
        state.stopped = stopped;
        true
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        self.updates.subscribe()
    }
    fn waiting(&self) -> BTreeMap<String, usize> {
        self.waiting.lock().unwrap().clone()
    }
    fn subscribe_waiting(&self) -> watch::Receiver<u64> {
        self.waiting_updates.subscribe()
    }
}
fn rule(percent: u8) -> Arc<ProviderProfileConfig> {
    Arc::new(ProviderProfileConfig {
        provider_type: ProviderTypeConfig::OpenAiCodex,
        base_url: "https://unused.invalid".into(),
        credential: profile("first").credential,
        stop_at_quota_used_percent: Some(percent),
        ..Default::default()
    })
}
fn applied(
    entries: &[(&str, Arc<ProviderProfileConfig>)],
) -> BTreeMap<String, Arc<ProviderProfileConfig>> {
    entries
        .iter()
        .map(|(name, profile)| ((*name).to_owned(), profile.clone()))
        .collect()
}
fn used(percent: u16) -> Fetched {
    Fetched {
        windows: windows(),
        basis: QuotaBasis {
            used_bp: Some(percent * 100),
            used_unknown: false,
            balance_cents: None,
        },
    }
}
fn routing_of(w: &World, name: &str) -> Option<QuotaRouting> {
    w.service
        .snapshot()
        .profiles
        .into_iter()
        .find(|p| p.profile == name)
        .and_then(|p| p.routing)
}
fn used_rule(routing: &QuotaRouting) -> &QuotaUsedRule {
    routing.used.as_ref().unwrap()
}

// Given: a profile whose applied rule is 90% and whose reading says 92%, without any client asking
// When: the saved settings change (as a save does), then a 95% rule is applied
// Then: the profile is read at once and stopped; saving changes nothing; the applied rule
//       releases the stop in the same publish, with Routing on the new threshold
#[tokio::test(start_paused = true)]
async fn a_saved_change_waits_for_the_runtime_to_apply_it() {
    let rules = FakeRules::new(applied(&[("work", rule(90))]));
    let mut w = world_with(vec![profile("first")], Some(rules.clone()));
    w.event().await;
    let call = w.calls.recv().await.unwrap();
    call.answer.send(Ok(used(92))).unwrap();
    w.event().await;
    let stopped = routing_of(&w, "work").unwrap();
    assert_eq!(stopped.state, QuotaRoutingState::Stopped);
    assert_eq!(used_rule(&stopped).threshold_percent, 90);
    assert_eq!(rules.stopped().len(), 1);
    w.change(vec![profile("first")]).await;
    assert_eq!(
        routing_of(&w, "work").unwrap(),
        stopped,
        "a save is not applied"
    );
    assert_eq!(rules.stopped().len(), 1);
    rules.apply(applied(&[("work", rule(95))]));
    w.event().await;
    let open = routing_of(&w, "work").unwrap();
    assert_eq!(open.state, QuotaRoutingState::Open);
    assert_eq!(used_rule(&open).threshold_percent, 95);
    assert!(rules.stopped().is_empty());
    w.tasks.shutdown().await.unwrap();
}

// Given: a reload that applies 95% while the supervisor judges a 92% reading against 90%
// Then: the verdict on the old rule is thrown away: it is never published and never adopted
#[tokio::test(start_paused = true)]
async fn a_verdict_on_replaced_rules_is_never_published() {
    let rules = FakeRules::new(applied(&[("work", rule(90))]));
    let mut w = world_with(vec![profile("first")], Some(rules.clone()));
    w.event().await;
    let call = w.calls.recv().await.unwrap();
    *rules.reload.lock().unwrap() = Some(applied(&[("work", rule(95))]));
    call.answer.send(Ok(used(92))).unwrap();
    w.event().await;
    let routing = routing_of(&w, "work").unwrap();
    assert_eq!(routing.state, QuotaRoutingState::Open);
    assert_eq!(used_rule(&routing).threshold_percent, 95);
    assert!(
        rules
            .state
            .lock()
            .unwrap()
            .adopted
            .iter()
            .all(BTreeMap::is_empty),
        "the runtime never accepted a stop made on the old rule"
    );
    w.tasks.shutdown().await.unwrap();
}

// Given: a stopped profile
// When: its next reading fails
// Then: it is no longer stopped: what cannot be judged does not stop
#[tokio::test(start_paused = true)]
async fn a_failed_reading_releases_the_stop() {
    let rules = FakeRules::new(applied(&[("work", rule(90))]));
    let mut w = world_with(vec![profile("first")], Some(rules.clone()));
    w.event().await;
    w.calls
        .recv()
        .await
        .unwrap()
        .answer
        .send(Ok(used(92)))
        .unwrap();
    w.event().await;
    assert_eq!(rules.stopped().len(), 1);
    w.calls
        .recv()
        .await
        .unwrap()
        .answer
        .send(Err(network()))
        .unwrap();
    w.event().await;
    assert!(rules.stopped().is_empty());
    let routing = routing_of(&w, "work").unwrap();
    assert_eq!(routing.state, QuotaRoutingState::Undetermined);
    w.tasks.shutdown().await.unwrap();
}

// Given: a profile that has an applied rule but is not shown in the status bar (its saved
//        Show quota is off, or a project layer wrote it)
// Then: it is read and judged without a query, flagged as hidden from the footer, and it
//       survives a change of the saved settings
#[tokio::test(start_paused = true)]
async fn a_rule_reads_a_profile_the_footer_does_not_show() {
    let rules = FakeRules::new(applied(&[("work", rule(90))]));
    let mut w = world_with(vec![], Some(rules.clone()));
    w.event().await;
    w.calls
        .recv()
        .await
        .unwrap()
        .answer
        .send(Ok(used(92)))
        .unwrap();
    w.event().await;
    let shown = w.service.snapshot().profiles;
    assert_eq!(shown.len(), 1);
    assert!(shown[0].hidden_from_status_bar);
    assert_eq!(
        shown[0].routing.as_ref().unwrap().state,
        QuotaRoutingState::Stopped
    );
    w.change(vec![]).await;
    assert_eq!(w.service.snapshot().profiles.len(), 1);
    assert_eq!(rules.stopped().len(), 1);
    w.tasks.shutdown().await.unwrap();
}

// Given: an applied rule on an Agent SDK (offline) profile, and one on a native profile
// Then: only the native one is fetched; the SDK one is neither listed nor stopped
#[tokio::test(start_paused = true)]
async fn an_agent_sdk_profile_is_never_fetched_for_its_rule() {
    let sdk = Arc::new(ProviderProfileConfig {
        provider_type: ProviderTypeConfig::AnthropicSubscription,
        backend: Some(config::ProviderBackendConfig::AgentSdk {
            offline_mock: None,
            live: None,
            max_resident_sessions: None,
        }),
        stop_at_quota_used_percent: Some(90),
        ..Default::default()
    });
    let rules = FakeRules::new(applied(&[("a-sdk", sdk), ("work", rule(90))]));
    let mut w = world_with(vec![], Some(rules.clone()));
    w.event().await;
    let call = w.calls.recv().await.unwrap();
    assert_eq!(call.profile.name, "work");
    call.answer.send(Ok(used(92))).unwrap();
    w.event().await;
    let names: Vec<_> = w
        .service
        .snapshot()
        .profiles
        .into_iter()
        .map(|p| p.profile)
        .collect();
    assert_eq!(names, ["work"]);
    assert!(w.calls.try_recv().is_err());
    w.tasks.shutdown().await.unwrap();
}

// Given: 64 shown profiles and one more with an applied rule that sorts after them
// When: another shown profile is saved, ahead of it by name
// Then: the list stays at 64, and the profile that judges new runs is in it and still stopped
#[tokio::test(start_paused = true)]
async fn the_limit_keeps_the_profiles_that_judge_and_saving_does_not_push_them_out() {
    let names: Vec<String> = (0..64).map(|n| format!("p{n:02}")).collect();
    let shown = |names: &[String]| -> Vec<Profile> {
        names
            .iter()
            .map(|name| Profile {
                name: name.clone(),
                ..profile("first")
            })
            .collect()
    };
    let rules = FakeRules::new(applied(&[("zz", rule(90))]));
    let mut w = world_with(shown(&names), Some(rules.clone()));
    w.event().await;
    let mut held = Vec::new();
    let mut stopped = false;
    while !stopped {
        let call = w.calls.recv().await.unwrap();
        if call.profile.name == "zz" {
            call.answer.send(Ok(used(92))).unwrap();
            stopped = true;
        } else {
            held.push(call);
        }
    }
    w.event().await;
    assert_eq!(w.service.snapshot().profiles.len(), 64);
    assert!(
        w.service
            .snapshot()
            .profiles
            .iter()
            .any(|p| p.profile == "zz")
    );
    assert_eq!(rules.stopped().len(), 1);
    let mut more = names.clone();
    more.push("a-new".into());
    w.change(shown(&more)).await;
    let snapshot = w.service.snapshot();
    assert_eq!(snapshot.profiles.len(), 64);
    assert!(snapshot.profiles.iter().any(|p| p.profile == "zz"));
    assert_eq!(rules.stopped().len(), 1, "the stop is kept");
    drop(held);
    w.tasks.shutdown().await.unwrap();
}

fn openrouter_rule(management: Option<&str>) -> Arc<ProviderProfileConfig> {
    Arc::new(ProviderProfileConfig {
        provider_type: ProviderTypeConfig::Openrouter,
        stop_below_balance_usd: Some(5),
        management_credential: management.map(|account| CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: account.into(),
        }),
        ..Default::default()
    })
}
fn balance_of(cents: i64) -> Fetched {
    Fetched {
        windows: vec![],
        basis: QuotaBasis {
            used_bp: None,
            used_unknown: true,
            balance_cents: Some(cents),
        },
    }
}

// Given: an OpenRouter profile stopped on a $3.00 balance, with a reading in flight
// When: the applied configuration adds, changes or drops its Management key reference
// Then: the old entry, its stop and its late answer are gone at once: the profile is Loading, cannot
//       be judged and is not stopped, and the next reading is made for the new reference
#[tokio::test(start_paused = true)]
async fn a_management_reference_change_starts_a_new_source() {
    for (from, to) in [
        (Some("one"), None),
        (None, Some("one")),
        (Some("one"), Some("two")),
    ] {
        let rules = FakeRules::new(applied(&[("or", openrouter_rule(from))]));
        let mut w = world_with(vec![], Some(rules.clone()));
        w.event().await;
        let first = w.calls.recv().await.unwrap();
        assert_eq!(first.profile.kind, QuotaProvider::Openrouter);
        assert_eq!(
            first.profile.management_credential.is_some(),
            from.is_some()
        );
        first.answer.send(Ok(balance_of(300))).unwrap();
        w.event().await;
        assert_eq!(rules.stopped().len(), 1, "{from:?} -> {to:?}");
        let old = w.calls.recv().await.unwrap();

        rules.apply(applied(&[("or", openrouter_rule(to))]));
        w.event().await;

        w.drops.recv().await.unwrap();
        assert!(old.answer.send(Ok(balance_of(300))).is_err());
        assert!(rules.stopped().is_empty(), "{from:?} -> {to:?}");
        let snapshot = w.service.snapshot();
        assert_eq!(snapshot.profiles[0].state, QuotaState::Loading);
        assert_eq!(
            routing_of(&w, "or").unwrap().state,
            QuotaRoutingState::Undetermined
        );
        let next = w.calls.recv().await.unwrap();
        assert_eq!(
            next.profile.management_credential,
            to.map(|account| CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: account.into(),
            })
        );
        next.answer.send(Ok(balance_of(300))).unwrap();
        w.event().await;
        assert_eq!(rules.stopped().len(), 1, "judged again on the new source");
        w.tasks.shutdown().await.unwrap();
    }
}

// Given: a saved OpenRouter profile that shows its quota / Then: it is listed with the Management
// reference it names, and its kind is OpenRouter
#[test]
fn an_openrouter_profile_is_listed_with_its_management_reference() {
    let mut config = config::Config::default();
    config
        .providers
        .insert("or".into(), (*openrouter_rule(Some("one"))).clone());
    let listed = profiles(&config);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, QuotaProvider::Openrouter);
    assert!(listed[0].management_credential.is_some());
}

// Given: a stopped profile
// When: runs start to wait for it, one more joins, and then all are released
// Then: each change of the count is published again with the count in Routing; a profile with no
//       waiting run carries none, and nothing but the count differs between the snapshots
#[tokio::test(start_paused = true)]
async fn a_change_of_the_waiting_count_is_published_again() {
    let rules = FakeRules::new(applied(&[("work", rule(90))]));
    let mut w = world_with(vec![profile("first")], Some(rules.clone()));
    w.event().await;
    w.calls
        .recv()
        .await
        .unwrap()
        .answer
        .send(Ok(used(92)))
        .unwrap();
    w.event().await;
    let stopped = routing_of(&w, "work").unwrap();
    assert_eq!(stopped.state, QuotaRoutingState::Stopped);
    assert_eq!(stopped.waiting, 0);
    let wire = serde_json::to_value(&stopped).unwrap();
    assert!(wire.get("waiting").is_none(), "no waiting run, no field");

    rules.hold("work", 1);
    w.event().await;
    assert_eq!(routing_of(&w, "work").unwrap().waiting, 1);
    rules.hold("work", 2);
    w.event().await;
    let two = routing_of(&w, "work").unwrap();
    assert_eq!(two.waiting, 2);
    assert_eq!(QuotaRouting { waiting: 0, ..two }, stopped);

    rules.hold("work", 0);
    w.event().await;
    assert_eq!(routing_of(&w, "work").unwrap(), stopped);
    w.tasks.shutdown().await.unwrap();
}
