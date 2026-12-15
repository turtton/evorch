#![cfg(target_os = "linux")]
//! PR3 (ADR 0048 stage 3): one profile name, several runs that began under different
//! configurations, and the wire each of them really reaches. The real routing factory, runtime and
//! agent loop; the pinned bundle in the product sandbox with a loopback stand-in of the official
//! hosts for the SDK; a loopback Messages endpoint for the native client and for an unrelated
//! API-key lane. Which backend a run reached is read from the bytes each upstream received, not
//! from a value the host holds.
//!
//! A reload swaps the composed model of the running runtime (what a settings reload does); a cold
//! restart and a planned handoff bring up a second runtime over the same storage, as the
//! repository's restart evidence does.
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;
mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use claude_agent_sdk_support::continuity::{catalog, host_continuity_broken, message_ids};
use claude_agent_sdk_support::*;
use config::types::{AgentSdkLive, AgentSdkOfflineMock};
use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, ProviderBackendConfig, ProviderProfileConfig,
    ProviderTypeConfig,
};
use event_bus::{AgentRunPhase, EventBus};
use profile::Profile;
use providers::provider::claude_agent_sdk::{self as sdk, LoopbackUpstream};
use routing::{ComposeDeps, MapEnv};
use runtime::compose::SwitchableModel;
use runtime::quiesce::{RecoveryRecipe, ResumePolicy};
use runtime::{AgentRuntime, CurrentRecoveryAuthority, RunConfig, RunId};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::{Value, json};
use storage::recovery::restart::RestartMutation;
use tools::ToolExecutor;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const LANE: &str = "lane";
/// A second subscription profile, explicit native: a run on it holds an unused SDK pin on `PROFILE`.
const NATIVE_B: &str = "claude-b";
const SNAPSHOT_VERSION: u32 = 5;

/// What the configuration of one moment says about the profile.
#[derive(Clone, Copy, Debug)]
enum Epoch {
    /// Before the default changed: an explicit SDK backend.
    ExplicitSdk,
    /// An explicit native backend, with the SDK's launch material kept beside it.
    ExplicitNative,
    /// The default of PR3: no `backend`, the launch material in `sdk_live`.
    Default,
}

/// Where a request of a run arrived.
#[derive(Debug, PartialEq, Eq)]
enum Wire {
    Sdk,
    Native,
    Lane,
}

/// Every request the Messages endpoint of the native client and the lane received, with the
/// credential kind it carried.
#[derive(Default)]
struct Received(Mutex<Vec<(Wire, String)>>);

struct Endpoint(Arc<Received>);

impl Respond for Endpoint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let wire = if request.headers.contains_key("authorization") {
            Wire::Native
        } else {
            Wire::Lane
        };
        self.0
            .0
            .lock()
            .unwrap()
            .push((wire, String::from_utf8_lossy(&request.body).into_owned()));
        let events = [
            (
                "message_start",
                json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            ),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let sse = events
            .into_iter()
            .map(|(name, value)| format!("event: {name}\ndata: {value}\n\n"))
            .collect::<String>();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(sse)
    }
}

/// A runtime over the shared storage, with the model it reloads.
struct Live {
    runtime: AgentRuntime,
    composed: Arc<runtime::compose::RoutedModel>,
    bus: Arc<EventBus>,
    model: Arc<SwitchableModel>,
    events: event_bus::EventReceiver,
}

/// What the configurations of every moment are made from.
struct Parts {
    received: Arc<Received>,
    server: MockServer,
    profile: Profile,
    bundle: std::path::PathBuf,
}

struct World {
    rig: Rig,
    live: Live,
    parts: Parts,
    _root: tempfile::TempDir,
    /// Guards of a restarted process that must outlive the test body.
    keep: Vec<Box<dyn std::any::Any>>,
}

fn run_config_on(profile: &str) -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        model_preference: Some(runtime::ModelPreference {
            profile: profile.into(),
            model: Some(MODEL.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    }
}

impl Parts {
    fn config(&self, epoch: Epoch) -> Config {
        let live = AgentSdkLive {
            bundle: self.bundle.clone(),
            store: self.profile.dir.clone(),
            expected_account: self.profile.account().as_str().to_owned(),
        };
        let (backend, sdk_live) = match epoch {
            Epoch::ExplicitSdk => (
                Some(ProviderBackendConfig::AgentSdk {
                    offline_mock: None::<AgentSdkOfflineMock>,
                    live: Some(live),
                    max_resident_sessions: None,
                }),
                None,
            ),
            Epoch::ExplicitNative => (Some(ProviderBackendConfig::Native), Some(live)),
            Epoch::Default => (None, Some(live)),
        };
        let mut config = config_with(ProviderProfileConfig {
            provider_type: ProviderTypeConfig::AnthropicSubscription,
            api_protocol: ApiProtocolConfig::AnthropicMessages,
            base_url: self.server.uri(),
            credential: CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: PROFILE.into(),
            },
            models: vec![config::ModelEntryConfig::enabled(MODEL)],
            default_model: MODEL.into(),
            backend,
            sdk_live,
            ..Default::default()
        });
        let mut lane = ProviderProfileConfig {
            provider_type: ProviderTypeConfig::Anthropic,
            api_protocol: ApiProtocolConfig::AnthropicMessages,
            base_url: self.server.uri(),
            credential: CredentialRefConfig::Env {
                var: "LANE_KEY".into(),
            },
            models: vec![config::ModelEntryConfig::enabled(MODEL)],
            default_model: MODEL.into(),
            ..Default::default()
        };
        lane.models[0].preset = Some("output-limit".into());
        config.providers.insert(LANE.into(), lane);
        let mut native_b = config.providers[PROFILE].clone();
        native_b.backend = Some(ProviderBackendConfig::Native);
        native_b.sdk_live = None;
        native_b.credential = CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: NATIVE_B.into(),
        };
        config.providers.insert(NATIVE_B.into(), native_b);
        config
    }

    fn compose(&self, config: &Config, bus: &Arc<EventBus>) -> Arc<runtime::compose::RoutedModel> {
        let credentials = tempfile::tempdir().unwrap().keep();
        let store: Arc<dyn CredentialStore> =
            Arc::new(FileCredentialStore::open(credentials.join("credentials")).unwrap());
        for account in [PROFILE, NATIVE_B] {
            store
                .set(
                    account,
                    &Secret::from(
                        json!({"access_token":"native-token","refresh_token":"native-refresh","expires_at":4102444800u64})
                            .to_string(),
                    ),
                )
                .unwrap();
        }
        let deps = ComposeDeps {
            credential_store: store,
            event_bus: Some(bus.clone()),
            env: Arc::new(MapEnv::from_iter([("LANE_KEY", "lane-key")])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        };
        runtime::compose::compose_routed_model(
            config,
            deps,
            Some(test_support::model_catalog_dir()),
        )
        .expect("the configuration composes")
    }
}

const PREDECESSOR_ID: &str = "sdk-mixed-cold-boot";

/// A runtime over the storage at `db`, composed from `epoch`, as a process that has just started.
fn bring_up(
    parts: &Parts,
    epoch: Epoch,
    dir: &test_socket_dir::SplitDir,
    db: &storage::Storage,
    executed: &Arc<Executed>,
) -> Live {
    let bus = Arc::new(EventBus::new(4096));
    let config = parts.config(epoch);
    runtime::apply_resident_session_limit(&config);
    let composed = parts.compose(&config, &bus);
    let model = Arc::new(SwitchableModel::new(composed.clone()));
    let mut executor = ToolExecutor::new(bus.clone());
    for tool in host_tools(executed) {
        executor.register(tool).unwrap();
    }
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("sdk-e2e.db"),
        ..Default::default()
    };
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor), model.clone())
        .with_run_store(runtime::RunStore::open(&storage_config, db.handle()).unwrap())
        .with_system_prompts(prompts());
    let events = bus.subscribe();
    Live {
        runtime,
        composed,
        bus,
        model,
        events,
    }
}

impl World {
    async fn start(epoch: Epoch) -> Self {
        let mock = mock::Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = sandbox::SpawnLedger::new();
        let work_base = dir.sockets().join("sdk");
        sdk::install_host_services(ledger.clone(), &work_base).unwrap();
        let root = profile::private_dir();
        let profile = Profile::create(root.path(), "max", false);
        profile.serve(&mock);
        sdk::redirect_live_launches_to(Some(LoopbackUpstream::new(mock.addr, ca).unwrap()));
        let received = Arc::new(Received::default());
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(Endpoint(received.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data":[{"id":MODEL}],"has_more":false})),
            )
            .mount(&server)
            .await;
        let parts = Parts {
            received,
            server,
            profile,
            bundle: bundle_dir(),
        };
        let storage_config = storage::StorageConfig {
            db_path: dir.path().join("sdk-e2e.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(storage_config).unwrap();
        let executed = Arc::new(Executed::default());
        let live = bring_up(&parts, epoch, &dir, &db, &executed);
        let rig = Rig {
            runtime: live.runtime.clone(),
            bus: live.bus.clone(),
            mock,
            ledger,
            executed,
            dir,
            work_base,
            db: Some(db),
            bundle: parts.bundle.clone(),
        };
        Self {
            rig,
            live,
            parts,
            _root: root,
            keep: Vec::new(),
        }
    }

    /// A settings reload: the running runtime's model is swapped for one composed from `epoch`.
    fn reload(&mut self, epoch: Epoch) {
        let config = self.parts.config(epoch);
        self.live.composed = self.parts.compose(&config, &self.live.bus);
        self.live.model.replace(self.live.composed.clone());
    }

    async fn chat(&mut self, thread: &str, token: &str, profile: &str) -> RunId {
        let run = self
            .live
            .runtime
            .delegate_chat(
                thread,
                runtime::Role::Worker,
                format!("{token} opening message"),
                run_config_on(profile),
            )
            .expect("the chat starts");
        waiting(&mut self.live.events, run).await;
        run
    }

    async fn turn(&mut self, run: RunId, token: &str) {
        self.live
            .runtime
            .send_message(run, format!("{token} next message"))
            .unwrap();
        waiting(&mut self.live.events, run).await;
    }

    /// The upstreams that received a request carrying `token`.
    fn reached(&self, token: &str) -> Vec<Wire> {
        let mut wires = Vec::new();
        if self
            .rig
            .mock
            .requests()
            .iter()
            .any(|request| request.body.to_string().contains(token))
        {
            wires.push(Wire::Sdk);
        }
        let received = self.parts.received.0.lock().unwrap();
        for wanted in [Wire::Native, Wire::Lane] {
            if received
                .iter()
                .any(|(wire, body)| *wire == wanted && body.contains(token))
            {
                wires.push(wanted);
            }
        }
        wires
    }

    /// `token` reached exactly the upstream `wire`, and no other.
    fn assert_reached(&self, token: &str, wire: Wire) {
        assert_eq!(self.reached(token), [wire], "{token}");
    }
}

/// The runs of one scenario, and the thread each was started in.
struct Runs {
    old_sdk: RunId,
    old_sdk_broken: RunId,
    old_native: RunId,
    new_default: RunId,
    after_rollback: RunId,
    lane: RunId,
}

impl Runs {
    fn threads(&self) -> Vec<(RunId, &'static str)> {
        vec![
            (self.old_sdk, "t-old-sdk"),
            (self.old_sdk_broken, "t-old-sdk-broken"),
            (self.old_native, "t-old-native"),
            (self.new_default, "t-new-default"),
            (self.after_rollback, "t-after-rollback"),
            (self.lane, "t-lane"),
        ]
    }

    fn profile_of(&self, run: RunId) -> &'static str {
        if run == self.lane { LANE } else { PROFILE }
    }
}

/// Runs begun under three configurations of one profile name, with reloads between them: an SDK
/// run under an explicit SDK backend (and a second one whose record the test breaks later), a
/// native run under an explicit native one, a new run under the default, a new run after the
/// default was rolled back to explicit native, and a lane on another provider.
async fn populate(world: &mut World) -> Runs {
    let old_sdk = world.chat("t-old-sdk", "OLDSDK-1", PROFILE).await;
    world.assert_reached("OLDSDK-1", Wire::Sdk);
    let old_sdk_broken = world.chat("t-old-sdk-broken", "BROKEN-1", PROFILE).await;
    world.assert_reached("BROKEN-1", Wire::Sdk);
    let lane = world.chat("t-lane", "LANE-1", LANE).await;
    world.assert_reached("LANE-1", Wire::Lane);

    world.reload(Epoch::ExplicitNative);
    let old_native = world.chat("t-old-native", "OLDNATIVE-1", PROFILE).await;
    world.assert_reached("OLDNATIVE-1", Wire::Native);
    world.turn(old_sdk, "OLDSDK-2").await;
    world.assert_reached("OLDSDK-2", Wire::Sdk);

    world.reload(Epoch::Default);
    let new_default = world.chat("t-new-default", "NEWDEFAULT-1", PROFILE).await;
    world.assert_reached("NEWDEFAULT-1", Wire::Sdk);
    world.turn(old_native, "OLDNATIVE-2").await;
    world.assert_reached("OLDNATIVE-2", Wire::Native);
    world.turn(old_sdk, "OLDSDK-3").await;
    world.assert_reached("OLDSDK-3", Wire::Sdk);
    world.turn(lane, "LANE-2").await;
    world.assert_reached("LANE-2", Wire::Lane);

    world.reload(Epoch::ExplicitNative);
    let after_rollback = world.chat("t-after-rollback", "ROLLBACK-1", PROFILE).await;
    world.assert_reached("ROLLBACK-1", Wire::Native);
    world.turn(new_default, "NEWDEFAULT-2").await;
    world.assert_reached("NEWDEFAULT-2", Wire::Sdk);
    world.turn(old_sdk, "OLDSDK-4").await;
    world.assert_reached("OLDSDK-4", Wire::Sdk);
    world.turn(old_native, "OLDNATIVE-3").await;
    world.assert_reached("OLDNATIVE-3", Wire::Native);
    Runs {
        old_sdk,
        old_sdk_broken,
        old_native,
        new_default,
        after_rollback,
        lane,
    }
}

/// After a restart: every run goes on at the upstream it began on, the run whose SDK record was
/// broken (`broken`) alone ends with a reason, and a run begun now follows `new_run`.
async fn verify_after(world: &mut World, runs: &Runs, broken: bool, new_run: Wire, tag: &str) {
    for (run, wire) in [
        (runs.old_sdk, Wire::Sdk),
        (runs.new_default, Wire::Sdk),
        (runs.old_native, Wire::Native),
        (runs.after_rollback, Wire::Native),
        (runs.lane, Wire::Lane),
    ] {
        let token = format!("{tag}-{run}");
        world.turn(run, &token).await;
        world.assert_reached(&token, wire);
    }
    let token = format!("{tag}-broken");
    let reached_before = world.reached(&token);
    assert!(reached_before.is_empty());
    let mut watching = world.live.bus.subscribe();
    world
        .live
        .runtime
        .send_message(runs.old_sdk_broken, format!("{token} next message"))
        .unwrap();
    if broken {
        let phase = world.live.runtime.wait(runs.old_sdk_broken).await.unwrap();
        assert_eq!(
            phase,
            AgentRunPhase::Error,
            "the broken record ends its run"
        );
        let reason = watching
            .drain_pending_snapshot()
            .iter()
            .find_map(|event| match &event.kind {
                event_bus::EventKind::Lifecycle(
                    event_bus::LifecycleEvent::AgentRunStateChanged {
                        to: AgentRunPhase::Error,
                        reason,
                        ..
                    },
                ) => reason.clone(),
                _ => None,
            })
            .expect("the run ended with a reason");
        assert!(!reason.trim().is_empty());
        assert!(
            !reason.contains("not a record"),
            "the record's content is not shown: {reason}"
        );
        assert!(
            world.reached(&token).is_empty(),
            "nothing of the run reached any upstream: {:?}",
            world.reached(&token)
        );
    } else {
        waiting(&mut world.live.events, runs.old_sdk_broken).await;
        world.assert_reached(&token, Wire::Sdk);
    }
    let fresh = format!("{tag}-fresh");
    world.chat(&format!("t-fresh-{tag}"), &fresh, PROFILE).await;
    world.assert_reached(&fresh, new_run);
}

async fn seal(
    old: &AgentRuntime,
    runs: &[RunId],
    identity: &core_instance::ConfigIdentity,
    writer: &storage::StorageHandle,
) -> storage::recovery::restart::RestartTransaction {
    use storage::recovery::restart::{RestartPurpose, clean_stop::SealCommit};
    let attempt = old.begin_clean_stop().unwrap();
    let budget = std::time::Duration::from_secs(24 * 60 * 60);
    old.wait_quiesced().await.unwrap();
    old.interrupt_clean_stop(&attempt, tokio::time::Instant::now() + budget)
        .unwrap();
    let capture = old.reserve_clean_stop_capture(&attempt).unwrap();
    old.retire_clean_stop(&attempt).unwrap();
    old.join_clean_stop_runs().await.unwrap();
    let mut metadata = support::fixture_restart_metadata(PREDECESSOR_ID);
    metadata.purpose = RestartPurpose::CleanStop;
    metadata.config_identity = identity.identity().into();
    metadata.old_epoch = 1;
    metadata.old_build = "predecessor-build".into();
    metadata.snapshot_version = SNAPSHOT_VERSION;
    metadata.storage_version = *storage::supported_schema_versions().unwrap().end();
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    let tx = writer
        .mutate_restart(
            PREDECESSOR_ID.into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let recipes: BTreeMap<RunId, RecoveryRecipe> = runs
        .iter()
        .map(|run| {
            (
                *run,
                RecoveryRecipe {
                    settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )
        })
        .collect();
    let captured = old
        .write_clean_stop_capture(
            &capture,
            &recipes,
            &std::collections::BTreeSet::new(),
            &std::collections::BTreeSet::new(),
            tx,
        )
        .unwrap();
    let commit = SealCommit::new(std::time::Instant::now() + budget);
    writer.barrier_for_clean_stop(&commit).unwrap();
    writer
        .mutate_restart(
            PREDECESSOR_ID.into(),
            Some(captured.revision),
            RestartMutation::SealCleanStop {
                capture_digest: captured.manifest_digest.unwrap(),
                commit,
            },
        )
        .unwrap()
}

impl World {
    /// Activates every component of the new process's recovery plan, each with its own runs.
    fn activate_all(
        &mut self,
        runs: &Runs,
        leases: &storage::SharedLeases,
        ownership: &std::path::Path,
        db_path: &std::path::Path,
    ) {
        let restarted = &self.live.runtime;
        for (run, thread) in runs.threads() {
            restarted.bind_thread_root(thread, run).unwrap();
        }
        let plan = restarted.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 6, "{plan:?}");
        for component in &plan.components {
            let startup = leases
                .recovery_startup_complete(db_path, ownership)
                .unwrap();
            let mut paused = restarted
                .prepare_component(component, startup, ownership)
                .unwrap();
            restarted
                .restore_relations_and_continuations(&mut paused)
                .unwrap();
            let authority = CurrentRecoveryAuthority {
                members: component
                    .runs
                    .iter()
                    .map(|run| (*run, run_config_on(runs.profile_of(*run))))
                    .collect(),
            };
            let reservation = restarted
                .reserve_automatic_activation(&paused.claim().manifest_id)
                .unwrap();
            let (activated, publication) = restarted
                .activate_component(paused, authority, reservation)
                .unwrap();
            assert_eq!(activated, component.runs);
            publication.release();
        }
    }

    /// Waits until every run of the scenario is waiting again in the new process.
    async fn all_waiting(&mut self, runs: &Runs) {
        let mut pending: Vec<RunId> = runs.threads().into_iter().map(|(run, _)| run).collect();
        let waited = tokio::time::timeout(std::time::Duration::from_secs(120), async {
            while !pending.is_empty() {
                let event = self.live.events.recv().await.expect("the bus stays open");
                if let event_bus::EventKind::Lifecycle(
                    event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to, .. },
                ) = &event.kind
                {
                    if *to == AgentRunPhase::Waiting {
                        pending.retain(|run| &run.to_string() != run_id);
                    }
                    assert!(
                        !matches!(to, AgentRunPhase::Error | AgentRunPhase::Stopped),
                        "a restored run ended as {to:?}: {event:?}"
                    );
                }
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "never waiting again after the restart: {pending:?}"
        );
    }

    /// A clean stop of the old process and a cold boot of a new one over the same storage, composed
    /// from `epoch`. `edit_copies` runs while the core is down.
    async fn cold_restart(
        &mut self,
        runs: &Runs,
        epoch: Epoch,
        legacy: &[RunId],
        edit_copies: impl FnOnce(&Rig),
    ) {
        use core_instance::{ConfigIdentity, Instance, LaunchGuard};
        let config = storage::StorageConfig {
            db_path: self.rig.dir.path().join("sdk-e2e.db"),
            ..Default::default()
        };
        let dirs = test_socket_dir::SplitDir::new();
        let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
        let ids: Vec<RunId> = runs.threads().into_iter().map(|(run, _)| run).collect();
        // A build before the backend choice never saved it: from here the old core writes its
        // descriptors, intents and recovery members in that form.
        let before = read_before_legacy(&config.db_path, legacy);
        if !legacy.is_empty() {
            self.live
                .composed
                .save_pins_without_backend_metadata_for_tests();
        }
        let sealed = seal(
            &self.live.runtime,
            &ids,
            &identity,
            &self.rig.db.as_ref().unwrap().handle(),
        )
        .await;
        assert_eq!(sealed.components.len(), 6, "{sealed:?}");
        sdk::suspend_all().await;
        self.rig.settle().await;
        assert!(self.rig.children().is_empty(), "{:?}", self.rig.children());
        edit_copies(&self.rig);
        self.rig.db.take().unwrap().close();
        assert_legacy_read_back(&config.db_path, legacy, &before);
        self.rig.db = Some(storage::Storage::open(config.clone()).unwrap());
        self.live = bring_up(
            &self.parts,
            epoch,
            &self.rig.dir,
            self.rig.db.as_ref().unwrap(),
            &self.rig.executed,
        );
        let launch = LaunchGuard::acquire(&identity).unwrap();
        let instance = Arc::new(Instance::acquire(&launch, dirs.sockets()).unwrap());
        let ownership = self.rig.dir.path().join("ownership");
        let leases =
            storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO)
                .unwrap();
        let startup = leases
            .recovery_startup_complete(&config.db_path, &ownership)
            .unwrap();
        let restarted = self.live.runtime.clone();
        let boot = restarted
            .prepare_clean_cold_boot(
                instance
                    .cold_boot_proof(sealed.metadata.old_epoch + 1)
                    .unwrap(),
                startup.try_clone().unwrap(),
                &ownership,
                SNAPSHOT_VERSION,
            )
            .unwrap();
        let [seal] = restarted
            .inspect_clean_stop_seals(boot.storage_evidence())
            .unwrap()
            .try_into()
            .unwrap();
        restarted.adopt_clean_restart(boot, seal).unwrap();
        self.activate_all(runs, &leases, &ownership, &config.db_path);
        self.keep = vec![
            Box::new(leases),
            Box::new(instance),
            Box::new(launch),
            Box::new(dirs),
        ];
        self.all_waiting(runs).await;
    }
}

fn break_binding(rig: &Rig, run: RunId) {
    let copy = rig.copy_of(run).expect("the run has a copy");
    std::fs::write(copy.join("binding.json"), b"{ not a record").unwrap();
}

// Given: runs of one profile name begun under an explicit SDK backend, an explicit native one, the
//        default of PR3 and a rollback to explicit native, a lane on another provider, and an old
//        SDK run whose record is broken while the core is down
// When: the configuration is reloaded between them, and the core is stopped cleanly and booted
//       again from the rolled-back configuration
// Then: every request reached the upstream its run began on, before and after the restart; the
//       broken record ends its own run with nothing sent for it; a new run is native
#[tokio::test(flavor = "multi_thread")]
async fn runs_keep_their_upstream_across_reloads_and_a_cold_restart_and_a_broken_record_ends_only_its_run()
 {
    let mut world = World::start(Epoch::ExplicitSdk).await;
    let runs = populate(&mut world).await;
    let broken = runs.old_sdk_broken;
    world
        .cold_restart(&runs, Epoch::ExplicitNative, &[], |rig| {
            break_binding(rig, broken)
        })
        .await;
    verify_after(&mut world, &runs, true, Wire::Native, "COLD").await;
    sdk::suspend_all().await;
    world.rig.settle().await;
}

// Given: the same runs, whose old core wrote every saved form (run context, resume intent, recovery
//        member) without the backend metadata, as a build before the choice did, and which the
//        test read back from the database file before any restore
// When: the core boots again from the default of PR3 (the profile names no backend)
// Then: with no saved choice each run is judged by what it holds: the runs with an SDK session
//       record go on at the SDK (the broken one ends alone, nothing sent), the old native runs have
//       none and stay native although the default is now the SDK, and a new run is on the SDK
#[tokio::test(flavor = "multi_thread")]
async fn runs_without_a_saved_choice_are_judged_by_their_session_record_under_the_default() {
    let mut world = World::start(Epoch::ExplicitSdk).await;
    let runs = populate(&mut world).await;
    let broken = runs.old_sdk_broken;
    let legacy = [
        runs.old_sdk,
        runs.old_sdk_broken,
        runs.old_native,
        runs.new_default,
        runs.after_rollback,
    ];
    // One call and its result before the restart, so that the pairing is part of what must stay.
    world
        .turn(
            runs.old_sdk,
            &format!(r#"CALLTOK [call-tool:{READ}:{{"path":"a.txt"}}]"#),
        )
        .await;
    let original = last_sdk_request_with(&world, "CALLTOK");
    let input_before = provider_input_of(&world, runs.old_sdk);
    world
        .cold_restart(&runs, Epoch::Default, &legacy, |rig| {
            break_binding(rig, broken)
        })
        .await;
    verify_after(&mut world, &runs, true, Wire::Sdk, "LEGACY").await;
    world.turn(runs.old_sdk, "LEGACY2").await;
    let after = first_sdk_request_with(&world, &format!("LEGACY-{}", runs.old_sdk));
    let next = first_sdk_request_with(&world, "LEGACY2");
    let input_after = provider_input_of(&world, runs.old_sdk);
    assert_input_derived_continuity(
        runs.old_sdk,
        [&original, &after, &next],
        [&input_before, &input_after],
    );
    sdk::suspend_all().await;
    world.rig.settle().await;
}

/// The first request the SDK's upstream received that carries `token`: the one that introduced it.
fn first_sdk_request_with(world: &World, token: &str) -> mock::Recorded {
    world
        .rig
        .mock
        .requests()
        .into_iter()
        .find(|request| request.body.to_string().contains(token))
        .unwrap_or_else(|| panic!("no SDK request carried {token}"))
}

/// The last request the SDK's upstream received that carries `token`.
fn last_sdk_request_with(world: &World, token: &str) -> mock::Recorded {
    world
        .rig
        .mock
        .requests()
        .into_iter()
        .rfind(|request| request.body.to_string().contains(token))
        .unwrap_or_else(|| panic!("no SDK request carried {token}"))
}

/// The host's last saved provider input of `run`: what its affinity and settings are made of.
fn provider_input_of(world: &World, run: RunId) -> runtime::quiesce::ProviderInput {
    world
        .live
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .and_then(|intent| intent.provider_input)
        .expect("the run's last provider input is held")
}

/// The continuity a restart without a saved choice must keep, read from the input-derived mock
/// apart from which backend answered: the host's instructions, the history (with call IDs) as a
/// prefix, the tool catalog in the order the pinned CLI sends it, the logical affinity and
/// settings, and the cache read of the normal turn after the boundary.
fn assert_input_derived_continuity(
    run: RunId,
    [original, after, next]: [&mock::Recorded; 3],
    [before_input, after_input]: [&runtime::quiesce::ProviderInput; 2],
) {
    assert_eq!(host_continuity_broken(original, after), None);
    assert_eq!(host_continuity_broken(after, next), None);
    let names = |request: &mock::Recorded| -> Vec<String> {
        catalog(request)
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let mut sorted = names(original);
    sorted.sort();
    assert!(!sorted.is_empty(), "the request carries a tool catalog");
    assert_eq!(
        names(original),
        sorted,
        "the pinned CLI sends its tools by name"
    );
    let ids = message_ids(original);
    let call = ids
        .iter()
        .find(|(kind, _)| kind == "assistant:tool_use")
        .expect("the history holds a call");
    assert!(
        ids.contains(&("user:tool_result".to_owned(), call.1.clone())),
        "the call has its result under the same ID: {ids:?}"
    );
    assert_eq!(catalog(original), catalog(after));
    assert_eq!(catalog(after), catalog(next));
    assert_eq!(
        message_ids(original),
        message_ids(after)[..message_ids(original).len()],
        "the earlier calls and results keep their IDs"
    );
    assert_eq!(
        message_ids(after),
        message_ids(next)[..message_ids(after).len()]
    );
    assert_eq!(after.message_count, original.message_count + 2);
    assert_eq!(next.message_count, after.message_count + 2);
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    assert_eq!(before_input.affinity_key, run.to_string());
    assert_eq!(after_input.affinity_key, before_input.affinity_key);
    assert_eq!(settings(after_input), settings(before_input));
    assert!(
        next.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= after.prompt_bytes,
        "the normal turn after the boundary reused {} of {} input bytes",
        next.cached_bytes,
        after.prompt_bytes
    );
}

/// Waits for `run` to be waiting, and says what the bus showed when it did not come in time.
async fn waiting(events: &mut event_bus::EventReceiver, run: RunId) {
    let mut shown = Vec::new();
    let waited = tokio::time::timeout(std::time::Duration::from_secs(90), async {
        loop {
            let event = events.recv().await.expect("the bus stays open");
            shown.push(format!("{event:?}"));
            if let event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to, .. },
            ) = &event.kind
                && run_id == &run.to_string()
            {
                if *to == AgentRunPhase::Waiting {
                    return;
                }
                assert!(
                    !matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ),
                    "the run ended as {to:?}: {event:?}"
                );
            }
        }
    })
    .await;
    if waited.is_err() {
        let tail: Vec<String> = shown
            .iter()
            .rev()
            .take(12)
            .map(|line| line.chars().take(600).collect())
            .collect();
        panic!("{run} never waited; the last events: {tail:#?}");
    }
}

impl World {
    /// A planned handoff: the old process captures every run for the restart (quiesce, seal,
    /// tool snapshots), a new process composed from `epoch` adopts it over the same storage, and
    /// every run is activated again.
    async fn planned_handoff(&mut self, runs: &Runs, epoch: Epoch) {
        use runtime::quiesce::{HostRestartGate, HostRestartPhase};
        let storage = self.rig.db.as_ref().unwrap();
        let config = storage::StorageConfig {
            db_path: self.rig.dir.path().join("sdk-e2e.db"),
            ..Default::default()
        };
        let ids: Vec<RunId> = runs.threads().into_iter().map(|(run, _)| run).collect();
        let recipes: BTreeMap<RunId, RecoveryRecipe> = ids
            .iter()
            .map(|run| {
                (
                    *run,
                    RecoveryRecipe {
                        settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE
                            .into(),
                        policy: ResumePolicy::CoreOwned,
                        goal_id: None,
                        lane: None,
                        descriptor: None,
                    },
                )
            })
            .collect();
        let old = self.live.runtime.clone();
        old.begin_planned_restart_quiesce(&recipes).unwrap();
        old.wait_quiesced().await.unwrap();
        let fence = old.fence_dispatch_restart().await.unwrap();
        let gate = HostRestartGate::default();
        assert!(gate.transition(1, HostRestartPhase::Sealing));
        let sealed = gate.sealed(&old, 1, fence).await.unwrap();
        let old_inputs: BTreeMap<RunId, runtime::quiesce::ProviderInput> = old
            .resume_intents()
            .unwrap()
            .into_iter()
            .filter_map(|intent| intent.provider_input.map(|input| (intent.run_id, input)))
            .collect();
        assert_eq!(old_inputs.len(), ids.len());
        let mut metadata = support::fixture_restart_metadata("sdk-mixed-handoff");
        metadata.old_builtin_tool_names = old_inputs[&ids[0]]
            .request
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        metadata.planned_target_mut().unwrap().successor_build = "different-fixture-build".into();
        let tx = storage
            .handle()
            .mutate_restart(
                "sdk-mixed-handoff".into(),
                None,
                RestartMutation::Create(Box::new(metadata)),
            )
            .unwrap();
        let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
        old.persist_restart_capture_expected(&mut session).unwrap();
        for (run, input) in &old_inputs {
            old.persist_restart_tool_snapshot(
                &mut session,
                *run,
                &input.request.tools,
                "fixture-permissions",
            )
            .unwrap();
        }
        let committed = old.commit_restart_capture(&mut session).unwrap();
        storage
            .handle()
            .mutate_restart(
                "sdk-mixed-handoff".into(),
                Some(committed.revision),
                RestartMutation::Arm {
                    nonce_hash: "fixture-nonce".into(),
                },
            )
            .unwrap();
        sdk::suspend_all().await;
        self.rig.settle().await;
        assert!(self.rig.children().is_empty(), "{:?}", self.rig.children());

        self.live = bring_up(
            &self.parts,
            epoch,
            &self.rig.dir,
            self.rig.db.as_ref().unwrap(),
            &self.rig.executed,
        );
        let restarted = self.live.runtime.clone();
        let fixture_db = storage::Database::open(&config).unwrap();
        let proof =
            support::inherited_fixture_proof(&fixture_db, &self.rig.db.as_ref().unwrap().handle())
                .unwrap()
                .unwrap();
        restarted.adopt_restart_handoff(proof).unwrap();
        let tx = fixture_db
            .restart_transaction("sdk-mixed-handoff")
            .unwrap()
            .unwrap();
        for (run, input) in &old_inputs {
            let incarnation = tx
                .expected
                .iter()
                .find(|member| member.run_id == run.to_string())
                .unwrap()
                .incarnation
                .clone();
            let catalog = restarted.restart_builtin_tool_catalog(&input.request.tools);
            let evidence = restarted
                .prepare_restart_tool_evidence(
                    *run,
                    &incarnation,
                    input,
                    &catalog,
                    "fixture-permissions",
                )
                .unwrap();
            assert!(!evidence.boundary, "the catalog did not change");
        }
        let tx = fixture_db
            .restart_transaction("sdk-mixed-handoff")
            .unwrap()
            .unwrap();
        self.rig
            .db
            .as_ref()
            .unwrap()
            .handle()
            .mutate_restart(
                "sdk-mixed-handoff".into(),
                Some(tx.revision),
                RestartMutation::Ready { at_ms: 123 },
            )
            .unwrap();
        let ownership = self.rig.dir.path().join("ownership");
        let leases =
            storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO)
                .unwrap();
        self.activate_all(runs, &leases, &ownership, &config.db_path);
        self.keep = vec![Box::new(leases)];
        self.all_waiting(runs).await;
    }
}

// Given: the same runs as above, with the core's restart planned (a handoff to another build)
//        into a process composed from the default of PR3
// When: every run takes its next turn, and a new run starts
// Then: each went on at the upstream it began on (the old native run and the run begun after the
//       rollback stay native although the default is now the SDK), the old SDK runs stay on the
//       SDK, the lane stays on its provider, and the new run is on the SDK
#[tokio::test(flavor = "multi_thread")]
async fn runs_keep_their_upstream_across_a_planned_handoff_into_the_default() {
    let mut world = World::start(Epoch::ExplicitSdk).await;
    let runs = populate(&mut world).await;
    world.planned_handoff(&runs, Epoch::Default).await;
    verify_after(&mut world, &runs, false, Wire::Sdk, "HANDOFF").await;
    sdk::suspend_all().await;
    world.rig.settle().await;
}

/// What the persisted rows of a run say about its backend, read back from the database file by an
/// independent connection: the saved run context's descriptor, the durable resume intent and the
/// recovery member that copied the descriptor at capture.
mod persisted {
    use super::*;

    /// The chains of the host metadata a build before PR3's backend choice never wrote.
    pub const METADATA: [&str; 2] = ["@backend", "@first-sdk-end"];

    /// Every route pin among the `route_pins` arrays of `value`, wherever they are nested.
    pub fn pins(value: &Value) -> Vec<Value> {
        match value {
            Value::Object(map) => {
                let mut found = Vec::new();
                if let Some(Value::Array(own)) = map.get("route_pins") {
                    found.extend(own.iter().cloned());
                }
                for (key, child) in map {
                    if key != "route_pins" {
                        found.extend(pins(child));
                    }
                }
                found
            }
            Value::Array(items) => items.iter().flat_map(pins).collect(),
            _ => Vec::new(),
        }
    }

    pub fn is_metadata(pin: &Value) -> bool {
        METADATA.iter().any(|chain| pin["chain"] == *chain)
    }

    pub fn metadata(value: &Value) -> Vec<Value> {
        pins(value).into_iter().filter(is_metadata).collect()
    }

    pub fn others(value: &Value) -> Vec<Value> {
        pins(value)
            .into_iter()
            .filter(|pin| !is_metadata(pin))
            .collect()
    }

    pub fn descriptor(db_path: &std::path::Path, run: RunId) -> (storage::RunContextRecord, Value) {
        let record = storage::Database::open(&storage::StorageConfig {
            db_path: db_path.to_owned(),
            ..Default::default()
        })
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
        let value = serde_json::from_str(&record.config_json).unwrap();
        (record, value)
    }

    pub fn intent(db_path: &std::path::Path, run: RunId) -> Value {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let payload: String = conn
            .query_row(
                "SELECT payload FROM resume_intents WHERE run_id = ?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&payload).unwrap()
    }

    pub fn members(db_path: &std::path::Path, run: RunId) -> Vec<Value> {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let mut statement = conn
            .prepare("SELECT record_json FROM recovery_members WHERE run_id = ?1")
            .unwrap();
        statement
            .query_map([run.to_string()], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|text| serde_json::from_str(&text.unwrap()).unwrap())
            .collect()
    }
}

/// What the persisted rows of a legacy run held while the old core still wrote the backend
/// metadata.
struct LegacyBefore {
    descriptor: Value,
    intent: Value,
}

/// Reads the saved run context (`run_contexts.config_json`) and the durable resume intent
/// (`resume_intents.payload`) of every run of `legacy`, as the old core wrote them with the
/// metadata of the backend choice: the baseline the legacy form is compared with.
fn read_before_legacy(
    db_path: &std::path::Path,
    legacy: &[RunId],
) -> BTreeMap<RunId, LegacyBefore> {
    legacy
        .iter()
        .map(|run| {
            let (_, descriptor) = persisted::descriptor(db_path, *run);
            let intent = persisted::intent(db_path, *run);
            for (what, value) in [
                ("run_contexts.config_json", &descriptor),
                ("resume_intents.payload", &intent),
            ] {
                assert!(
                    !persisted::metadata(value).is_empty(),
                    "{run}: {what} holds the backend metadata that the legacy form lacks"
                );
            }
            (*run, LegacyBefore { descriptor, intent })
        })
        .collect()
}

/// After the old core wrote its last clean-stop capture without the backend metadata, and before a
/// new runtime restores anything, reads every persisted row of each legacy run back through
/// independent connections: the saved run context (`run_contexts.config_json`), the durable intent
/// (`resume_intents.payload`) and the recovery member (`recovery_members.record_json`). None holds
/// backend metadata; every other pin and the provider input are as the old core wrote them.
fn assert_legacy_read_back(
    db_path: &std::path::Path,
    legacy: &[RunId],
    before: &BTreeMap<RunId, LegacyBefore>,
) {
    for run in legacy {
        let (_, descriptor) = persisted::descriptor(db_path, *run);
        let intent = persisted::intent(db_path, *run);
        let members = persisted::members(db_path, *run);
        assert!(!members.is_empty(), "{run}: a recovery member was captured");
        for (what, value) in [
            ("run_contexts.config_json", &descriptor),
            ("resume_intents.payload", &intent),
        ] {
            assert!(
                persisted::metadata(value).is_empty(),
                "{run}: {what} still holds backend metadata: {:?}",
                persisted::metadata(value)
            );
        }
        for member in &members {
            assert!(
                persisted::metadata(member).is_empty(),
                "{run}: recovery_members.record_json holds backend metadata: {:?}",
                persisted::metadata(member)
            );
        }
        let earlier = &before[run];
        assert_eq!(
            persisted::others(&descriptor),
            persisted::others(&earlier.descriptor),
            "{run}: the other pins of the saved run context are as they were"
        );
        assert_eq!(
            persisted::others(&intent),
            persisted::others(&earlier.intent),
            "{run}: the other pins of the resume intent are as they were"
        );
        assert!(!earlier.intent["provider_input"].is_null());
        assert_eq!(
            intent["provider_input"], earlier.intent["provider_input"],
            "{run}: the provider input of the resume intent is as it was"
        );
    }
}

/// The route pins a run saved with its context, as the saved descriptor holds them.
fn saved_pins(world: &World, run: RunId) -> Vec<Value> {
    let saved = claude_agent_sdk_support::no_boundary::stored(&world.rig, run);
    let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
    descriptor["route_pins"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn pins_of_chain(pins: &[Value], chain: &str) -> Vec<(String, String, u64)> {
    pins.iter()
        .filter(|pin| pin["chain"] == chain)
        .map(|pin| {
            (
                pin["profile"].as_str().unwrap().to_owned(),
                pin["model"].as_str().unwrap().to_owned(),
                pin["position"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// Stops `run` as a user does and waits until its SDK record, if any, is reclaimed.
async fn stop(world: &mut World, run: RunId) {
    world.live.runtime.cancel(run).unwrap();
    world.live.runtime.wait(run).await.unwrap();
    world.rig.settle().await;
}

fn fork_seed(source: RunId, context_len: u64) -> runtime::ChatForkSeed {
    runtime::ChatForkSeed {
        source_run_id: source.to_string(),
        context_len,
    }
}

// Given: the default of PR3 (SDK for the unset profile) and a second subscription profile that is
//        explicit native, so that a run on it is pinned to native there and holds an SDK pin on the
//        first profile that it never used; the run is stopped
// When: its first turn is forked onto the same native profile, and the fork takes another input
// Then: the saved pins show the unused SDK pin and no SDK response, the fork is allowed, and both
//       of its inputs reach the native upstream and never the SDK
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_of_a_native_run_holding_an_unused_sdk_pin_reaches_native_with_every_input() {
    let mut world = World::start(Epoch::Default).await;
    let source = world.chat("t-fork-native-src", "FORKNAT-1", NATIVE_B).await;
    world.assert_reached("FORKNAT-1", Wire::Native);
    stop(&mut world, source).await;
    let pins = saved_pins(&world, source);
    assert_eq!(
        pins_of_chain(&pins, "@backend"),
        [
            (PROFILE.to_owned(), "agent-sdk".to_owned(), 0),
            (NATIVE_B.to_owned(), "native".to_owned(), 0)
        ],
        "an SDK pin it never used, and native where it ran: {pins:?}"
    );
    assert!(
        pins_of_chain(&pins, "@first-sdk-end").is_empty(),
        "no SDK response was ever in this history: {pins:?}"
    );

    let fork = world
        .live
        .runtime
        .delegate_chat_seeded(
            "t-fork-native",
            runtime::Role::Worker,
            "FORKNAT-2 opening message".into(),
            run_config_on(NATIVE_B),
            Some(fork_seed(source, 2)),
        )
        .expect("a fork of a native history is allowed");
    waiting(&mut world.live.events, fork).await;
    world.assert_reached("FORKNAT-2", Wire::Native);
    world.turn(fork, "FORKNAT-3").await;
    world.assert_reached("FORKNAT-3", Wire::Native);
    sdk::suspend_all().await;
    world.rig.settle().await;
}

// Given: the same configuration, and a run on the unset profile that the SDK really answered; the
//        run is stopped normally, which reclaims its SDK record
// When: its first turn is forked
// Then: the saved pins carry where the SDK first answered (message 2), the record is gone, and the
//       fork is refused with a reason before anything is sent to any upstream
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_of_a_conversation_the_sdk_answered_is_refused_after_its_record_is_gone() {
    let mut world = World::start(Epoch::Default).await;
    let source = world.chat("t-fork-sdk-src", "FORKSDK-1", PROFILE).await;
    world.assert_reached("FORKSDK-1", Wire::Sdk);
    stop(&mut world, source).await;
    assert!(
        !sdk::holds_session_record(&source.to_string()).unwrap(),
        "a normal stop reclaims the SDK record"
    );
    let pins = saved_pins(&world, source);
    assert_eq!(
        pins_of_chain(&pins, "@first-sdk-end"),
        [(PROFILE.to_owned(), String::new(), 2)],
        "the SDK's first response ended at message 2: {pins:?}"
    );

    let sdk_before = world.rig.mock.requests().len();
    let others_before = world.parts.received.0.lock().unwrap().len();
    let error = world
        .live
        .runtime
        .delegate_chat_seeded(
            "t-fork-sdk",
            runtime::Role::Worker,
            "FORKSDK-2 opening message".into(),
            run_config_on(PROFILE),
            Some(fork_seed(source, 2)),
        )
        .expect_err("the SDK's history is not forked");
    let runtime::RuntimeError::Model { reason } = error else {
        panic!("expected a refusal with a reason, got {error:?}");
    };
    assert!(reason.contains("Claude Agent SDK") && reason.contains("cannot be forked"));
    assert_eq!(world.rig.mock.requests().len(), sdk_before);
    assert_eq!(world.parts.received.0.lock().unwrap().len(), others_before);
    assert!(world.reached("FORKSDK-2").is_empty());
    sdk::suspend_all().await;
    world.rig.settle().await;
}

// Given: the default of PR3 and a new run whose first SDK response is held by the upstream while
//        the configuration is reloaded (the model that serves the request is replaced)
// When: the response is released and completes, the run is stopped (no further turn, its record
//       reclaimed), and its first turn is forked
// Then: the saved pins carry where the SDK first answered (message 2) although the model that
//       served the request was no longer the current one, and the fork is refused before anything
//       is sent to any upstream
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_while_the_first_sdk_answer_is_pending_does_not_lose_where_the_sdk_entered() {
    let mut world = World::start(Epoch::Default).await;
    let source = world
        .live
        .runtime
        .delegate_chat(
            "t-fork-reload-src",
            runtime::Role::Worker,
            "FORKRELOAD-1 [hold] opening message".into(),
            run_config_on(PROFILE),
        )
        .expect("the chat starts");
    // The request is at the upstream, unanswered.
    let arrived = async {
        while !world
            .rig
            .mock
            .requests()
            .iter()
            .any(|request| request.body.to_string().contains("FORKRELOAD-1"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), arrived)
        .await
        .expect("the first request reached the SDK's upstream");
    // Held: the run has not answered, so the reload really happens while the request is in flight.
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            waiting(&mut world.live.events, source)
        )
        .await
        .is_err(),
        "the first answer is still pending"
    );
    world.reload(Epoch::Default);
    world.rig.mock.release();
    waiting(&mut world.live.events, source).await;
    stop(&mut world, source).await;
    assert!(!sdk::holds_session_record(&source.to_string()).unwrap());
    let pins = saved_pins(&world, source);
    assert_eq!(
        pins_of_chain(&pins, "@first-sdk-end"),
        [(PROFILE.to_owned(), String::new(), 2)],
        "the answer that completed under the replaced model is still where the SDK entered: {pins:?}"
    );

    let sdk_before = world.rig.mock.requests().len();
    let others_before = world.parts.received.0.lock().unwrap().len();
    let error = world
        .live
        .runtime
        .delegate_chat_seeded(
            "t-fork-reload",
            runtime::Role::Worker,
            "FORKRELOAD-2 opening message".into(),
            run_config_on(PROFILE),
            Some(fork_seed(source, 2)),
        )
        .expect_err("the SDK's history is not forked");
    let runtime::RuntimeError::Model { reason } = error else {
        panic!("expected a refusal with a reason, got {error:?}");
    };
    assert!(reason.contains("Claude Agent SDK") && reason.contains("cannot be forked"));
    assert_eq!(world.rig.mock.requests().len(), sdk_before);
    assert_eq!(world.parts.received.0.lock().unwrap().len(), others_before);
    assert!(world.reached("FORKRELOAD-2").is_empty());
    sdk::suspend_all().await;
    world.rig.settle().await;
}
