//! A runtime over several Chat Completions profiles, a persistent run store and a replaceable
//! routed model, so a test can reload the configuration or restart the process mid-run.
use super::*;
use runtime::compose::SwitchableModel;

/// One Chat Completions profile serving one model from `url`, with an optional
/// `reasoning_replay` on its model entry.
pub(in crate::reasoning_replay_cache) struct Prov {
    pub profile: &'static str,
    pub model: &'static str,
    pub replay: Option<&'static str>,
    pub url: String,
}

impl Prov {
    pub fn new(
        profile: &'static str,
        model: &'static str,
        replay: Option<&'static str>,
        mock: &StreamingMockOpenAi,
    ) -> Self {
        Self {
            profile,
            model,
            replay,
            url: mock.base_url(),
        }
    }
}

pub(in crate::reasoning_replay_cache) struct Rig {
    pub directory: tempfile::TempDir,
    pub storage_config: storage::StorageConfig,
    pub storage: storage::Storage,
    credentials: Arc<FileCredentialStore>,
    pub events: EventReceiver,
    pub live: Arc<SwitchableModel>,
    pub runtime: AgentRuntime,
    bus: Arc<EventBus>,
}

impl Rig {
    /// The configuration of `providers`, with the worker chain `chain` (profile names, in order).
    pub fn config(providers: &[Prov], chain: &[&str]) -> Config {
        Self::config_with_compactor(providers, chain, &[], "structural")
    }

    /// [`Self::config`] with a compactor role chain and the given summarizer.
    pub fn config_with_compactor(
        providers: &[Prov],
        chain: &[&str],
        compactor: &[&str],
        summarizer: &str,
    ) -> Config {
        let mut text = String::new();
        for provider in providers {
            let replay = provider
                .replay
                .map(|mode| format!(r#", reasoning_replay = "{mode}""#))
                .unwrap_or_default();
            text.push_str(&format!(
                r#"
[providers.{profile}]
type = "openai-compatible"
base_url = "{url}"
api_key_env = "{KEY_ENV}"
models = [{{ id = "{model}", enabled = true{replay} }}]
default_model = "{model}"
[[routing.routes.{profile}]]
profile = "{profile}"
model = "{model}"
"#,
                profile = provider.profile,
                url = provider.url,
                model = provider.model,
            ));
        }
        let chain_of = |routes: &[&str]| {
            routes
                .iter()
                .map(|route| format!(r#"{{ route = "{route}" }}"#))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let chain = chain_of(chain);
        if !compactor.is_empty() {
            let compactor = chain_of(compactor);
            text.push_str(&format!(
                "\n[agents.roles.compactor]\nmodels = [{compactor}]\n"
            ));
        }
        text.push_str(&format!(
            r#"
[agents.worker]
models = [{chain}]
[compaction]
context_window_tokens = 1000000
threshold = 0.9
keep_recent_tokens = 1
max_summary_bytes = 8192
summarizer = "{summarizer}"
"#
        ));
        Config::load_standalone_text(&text).unwrap()
    }

    pub fn new(config: &Config) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let storage_config = storage::StorageConfig {
            db_path: directory.path().join("replay.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(storage_config.clone()).unwrap();
        let credentials =
            Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
        let (bus, events, live, runtime) = Self::process(
            directory.path(),
            &storage_config,
            &storage,
            &credentials,
            config,
        );
        Self {
            directory,
            storage_config,
            storage,
            credentials,
            events,
            live,
            runtime,
            bus,
        }
    }

    fn build(
        credentials: &Arc<FileCredentialStore>,
        bus: &Arc<EventBus>,
        config: &Config,
    ) -> Arc<runtime::compose::RoutedModel> {
        runtime::compose::compose_routed_model(
            config,
            routing::ComposeDeps {
                credential_store: credentials.clone(),
                env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
                event_bus: Some(bus.clone()),
                catalog: model::ModelCatalog::new(),
                factory: Default::default(),
            },
            Some(test_support::model_catalog_dir()),
        )
        .unwrap()
    }

    #[allow(clippy::type_complexity)]
    fn process(
        root: &std::path::Path,
        storage_config: &storage::StorageConfig,
        storage: &storage::Storage,
        credentials: &Arc<FileCredentialStore>,
        config: &Config,
    ) -> (
        Arc<EventBus>,
        EventReceiver,
        Arc<SwitchableModel>,
        AgentRuntime,
    ) {
        let bus = Arc::new(EventBus::new(4096));
        let events = bus.subscribe();
        let live = Arc::new(SwitchableModel::new(Self::build(credentials, &bus, config)));
        let mut executor = ToolExecutor::new(bus.clone());
        executor.register(Arc::new(BulkRead)).unwrap();
        let runtime = runtime::compose_runtime(RuntimeComposition {
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(root.join("user")),
            config,
            bus: bus.clone(),
            executor: Arc::new(executor),
            credential_store: credentials.clone(),
            env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
            model_source: ModelSource::Fixed(live.clone()),
            workspace: None,
        })
        .unwrap()
        .runtime
        .with_run_store(runtime::RunStore::open(storage_config, storage.handle()).unwrap())
        .with_compaction(config.compaction.clone());
        (bus, events, live, runtime)
    }

    /// Swap in a model built from `config`, as a configuration reload does.
    pub fn replace(&self, config: &Config) {
        self.live
            .replace(Self::build(&self.credentials, &self.bus, config));
    }

    /// A new process over the same storage: fresh bus, routed model and runtime.
    pub fn restart(&mut self, config: &Config) {
        let (bus, events, live, runtime) = Self::process(
            self.directory.path(),
            &self.storage_config,
            &self.storage,
            &self.credentials,
            config,
        );
        self.bus = bus;
        self.events = events;
        self.live = live;
        self.runtime = runtime;
    }

    /// The run's persisted messages.
    pub fn saved_messages(&self, run: RunId) -> Vec<providers::Message> {
        let record = storage::Database::open(&self.storage_config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .expect("the run has a saved context");
        serde_json::from_str(&record.messages_json).unwrap()
    }

    /// Run until `run` waits for input again; returns what happened meanwhile.
    pub async fn until_waiting(&mut self, run: RunId) -> Vec<Event> {
        through_phase(&mut self.events, run, AgentRunPhase::Waiting).await
    }
}
