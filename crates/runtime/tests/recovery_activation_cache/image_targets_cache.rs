//! What `delegate` offers of `multimodal_looker` and the Worker's `visual` category (#1956).
//!
//! A new run is offered what its configuration can serve with image input, and keeps that offer
//! for its whole life: a later turn, a reload, a restart and a model switch send the same tools.
//! Every expectation is read from the requests on the wire.

use super::*;
use runtime::ModelPreference;
use runtime::compose::SwitchableModel;
use runtime::prompt::default_role_triggers;

const LOOKER: &str = "looker-model";
const VISUAL: &str = "visual-model";
const OTHER: &str = "other-model";
const THREAD: &str = "image-targets";
const UNREADABLE: &str = event_bus::event::diagnostic_codes::SAVED_IMAGE_TARGET_MARKER_UNREADABLE;

#[derive(Debug, PartialEq, Eq)]
struct Offer {
    looker_spellings: &'static [&'static str],
    visual_category: bool,
    visual_guidance: bool,
    visual_names_looker: bool,
    looker_trigger: bool,
}

const SPELLINGS: &[&str] = &["multimodal_looker", "multimodallooker"];

const ALL_OFFERED: Offer = Offer {
    looker_spellings: SPELLINGS,
    visual_category: true,
    visual_guidance: true,
    visual_names_looker: true,
    looker_trigger: true,
};
const LOOKER_HIDDEN: Offer = Offer {
    looker_spellings: &[],
    visual_category: true,
    visual_guidance: true,
    visual_names_looker: false,
    looker_trigger: false,
};
const VISUAL_HIDDEN: Offer = Offer {
    looker_spellings: SPELLINGS,
    visual_category: false,
    visual_guidance: false,
    visual_names_looker: false,
    looker_trigger: true,
};
const BOTH_HIDDEN: Offer = Offer {
    looker_spellings: &[],
    visual_category: false,
    visual_guidance: false,
    visual_names_looker: false,
    looker_trigger: false,
};

fn branch<'a>(request: &'a Value, role: &str) -> Option<&'a Value> {
    let delegate = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "delegate")
        .expect("the run is offered delegate");
    delegate["parameters"]["properties"]["target"]["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| branch["properties"]["role"]["const"] == role)
}

fn offer(request: &Value) -> Offer {
    let spelled: Vec<_> = SPELLINGS
        .iter()
        .filter(|spelling| branch(request, spelling).is_some())
        .collect();
    assert!(
        spelled.is_empty() || spelled.len() == SPELLINGS.len(),
        "both spellings are offered together: {spelled:?}"
    );
    let category = &branch(request, "worker").unwrap()["properties"]["category"];
    let description = category["description"].as_str().unwrap();
    Offer {
        looker_spellings: if spelled.is_empty() { &[] } else { SPELLINGS },
        visual_category: category["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "visual"),
        visual_guidance: description.contains("visual: "),
        visual_names_looker: description.contains("multimodal_looker"),
        looker_trigger: request["instructions"]
            .as_str()
            .unwrap()
            .contains("- MultimodalLooker: "),
    }
}

fn prompts() -> Arc<SystemPromptCatalog> {
    Arc::new(
        prompt_builder(CONTRACT_BASELINE)
            .triggers(default_role_triggers())
            .build()
            .unwrap(),
    )
}

fn delegate_call(call: &str, target: Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        call,
        MODEL,
        0,
        call,
        "delegate",
        [json!({"target": target, "prompt": "Inspect /w/shot.png"}).to_string()],
    )
}

fn looker_call(call: &str) -> ScriptedResponse {
    delegate_call(call, json!({"role": "multimodal_looker"}))
}

/// The result the model was given for `call`.
fn result_of(request: &Value, call: &str) -> String {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .unwrap_or_else(|| panic!("no result of {call}"))["output"]
        .to_string()
}

fn assert_refused(request: &Value, call: &str) {
    let result = result_of(request, call);
    assert!(
        result.contains("target_unavailable") && result.contains("image_input"),
        "{call}: {result}"
    );
}

fn children(events: &[event_bus::Event], parents: &[RunId]) -> std::collections::BTreeSet<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, .. })
                if parents.iter().all(|parent| parent.to_string() != *run_id) =>
            {
                Some(run_id.clone())
            }
            _ => None,
        })
        .collect()
}

fn chat() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

struct Fixture {
    directory: test_socket_dir::SplitDir,
    mock: StreamingMockOpenAi,
    database: storage::StorageConfig,
}

struct Process {
    runtime: AgentRuntime,
    live: SwitchableModel,
    bus: Arc<EventBus>,
    events: EventReceiver,
    seen: Vec<event_bus::Event>,
}

impl Process {
    async fn through(&mut self, run: RunId, phase: AgentRunPhase) {
        self.seen
            .extend(through_phase(&mut self.events, run, phase).await);
    }

    async fn turn(&mut self, run: RunId) {
        self.through(run, AgentRunPhase::Waiting).await;
    }

    /// The rest of a turn whose delegation is served: the run also waits on its child.
    async fn child_returns(&mut self, run: RunId) {
        self.turn(run).await;
    }

    async fn send(&mut self, run: RunId, text: &str) {
        self.runtime.send_message(run, text.into()).unwrap();
        self.turn(run).await;
    }

    async fn start(&mut self, thread: &str, config: RunConfig) -> RunId {
        let run = self
            .runtime
            .delegate_chat(thread, Role::Orchestrator, "Original task".into(), config)
            .unwrap();
        self.turn(run).await;
        run
    }

    async fn stop(&mut self, run: RunId) {
        self.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        self.through(run, AgentRunPhase::Stopped).await;
        self.runtime.wait(run).await.unwrap();
    }

    async fn cancel(&mut self, run: RunId) {
        self.runtime.cancel(run).unwrap();
        self.runtime.wait(run).await.unwrap();
    }

    fn unreadable_markers(&self) -> Vec<Option<String>> {
        self.seen
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Diagnostic(diagnostic) if diagnostic.code == UNREADABLE => {
                    Some(diagnostic.run_id.clone())
                }
                _ => None,
            })
            .collect()
    }
}

impl Fixture {
    fn new(script: Vec<ScriptedResponse>) -> Self {
        let directory = test_socket_dir::SplitDir::new();
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            script,
            [MODEL, LOOKER, VISUAL, OTHER].map(String::from).to_vec(),
        );
        let base_url = mock.base_url();
        std::fs::create_dir_all(directory.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
        std::fs::write(
            config::project_main_config_path(directory.path()),
            format!(
                r#"
[providers.local]
type = "openai"
base_url = "{base_url}"
api_key_env = "{KEY_ENV}"
models = ["{MODEL}", "{OTHER}", "{LOOKER}", "{VISUAL}"]
default_model = "{MODEL}"
[providers.alternate]
type = "openai"
base_url = "{base_url}"
api_key_env = "{KEY_ENV}"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.orchestrator]]
profile = "local"
[[routing.routes.worker]]
profile = "local"
[[routing.routes.multimodal_looker]]
profile = "local"
model = "{LOOKER}"
[[routing.routes.visual]]
profile = "local"
model = "{VISUAL}"
[agents.worker.categories.visual]
models = [{{ route = "visual" }}]
[compaction]
context_window_tokens = 1000000
threshold = 0.9
summarizer = "structural"
"#
            ),
        )
        .unwrap();
        let database = storage::StorageConfig {
            db_path: directory.path().join("image-targets.db"),
            ..Default::default()
        };
        Self {
            directory,
            mock,
            database,
        }
    }

    /// The file's settings, with the models of the looker and of `visual` each accepting images
    /// or not.
    fn config(&self, looker_sees: bool, visual_sees: bool) -> Config {
        let root = self.directory.path();
        let mut config = Config::load(&LoadOptions {
            project_dir: Some(root.into()),
            user_config_dir: Some(root.join(config::PROJECT_CONFIG_DIR)),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        for entry in &mut config.providers.get_mut("local").unwrap().models {
            match entry.id.as_str() {
                LOOKER => entry.image_input = Some(looker_sees),
                VISUAL => entry.image_input = Some(visual_sees),
                _ => {}
            }
        }
        config
    }

    fn model(&self, config: &Config, bus: &Arc<EventBus>) -> Arc<dyn AgentModel> {
        let credentials =
            Arc::new(FileCredentialStore::open(self.directory.path().join("credentials")).unwrap());
        runtime::compose::compose_routed_model_shared(
            config,
            routing::ComposeDeps {
                credential_store: credentials,
                event_bus: Some(bus.clone()),
                env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
                catalog: model::ModelCatalog::new(),
                factory: routing::factory::FactoryOptions::default(),
            },
            Some(test_support::model_catalog_dir()),
            runtime::ProviderCapacity::from_config(config),
        )
        .unwrap()
    }

    fn storage(&self) -> storage::Storage {
        storage::Storage::open(self.database.clone()).unwrap()
    }

    fn process(&self, config: &Config, storage: &storage::Storage) -> Process {
        self.process_with_projects(config, storage, None)
    }

    fn process_with_projects(
        &self,
        config: &Config,
        storage: &storage::Storage,
        projects: Option<runtime::ProjectModelResolver>,
    ) -> Process {
        let bus = Arc::new(EventBus::new(1024));
        let events = bus.subscribe();
        let mut executor = ToolExecutor::new(bus.clone());
        executor.register(Arc::new(BulkRead)).unwrap();
        let live = SwitchableModel::new(self.model(config, &bus));
        let mut runtime =
            AgentRuntime::new(bus.clone(), Arc::new(executor), Arc::new(live.clone()))
                .with_run_store(runtime::RunStore::open(&self.database, storage.handle()).unwrap())
                .with_system_prompts(prompts())
                .with_compaction(config.compaction.clone());
        if let Some(projects) = projects {
            runtime = runtime.with_project_models(projects);
        }
        runtime.reload_model_settings(config);
        runtime.set_thread_scratch(Arc::new(runtime::scratch::ThreadScratch::at(
            self.directory.path().join("attachment-scratch"),
        )));
        Process {
            runtime,
            live,
            bus,
            events,
            seen: Vec::new(),
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == "/v1/responses")
            .map(|request| super::flat_tools_body(request.body))
            .collect()
    }

    fn saved_descriptor(&self, run: RunId) -> serde_json::Map<String, Value> {
        let record = storage::Database::open(&self.database)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        serde_json::from_str(&record.config_json).unwrap()
    }

    fn edit_descriptor(
        &self,
        storage: &storage::Storage,
        run: RunId,
        edit: impl FnOnce(&mut serde_json::Map<String, Value>),
    ) {
        let mut record = storage::Database::open(&self.database)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        let mut descriptor = serde_json::from_str(&record.config_json).unwrap();
        edit(&mut descriptor);
        record.config_json = serde_json::to_string(&descriptor).unwrap();
        storage.handle().upsert_run_context(&record).unwrap();
    }
}

/// What the requests of a restored run show: the tools, the instructions, the affinity and the
/// sent history are those of `before`, and the cache covers what was sent.
fn assert_continues(requests: &[Value], before: usize, events: &[event_bus::Event], run: RunId) {
    let sent = &requests[before - 1];
    for (index, request) in requests.iter().enumerate().skip(before) {
        assert_eq!(request["tools"], sent["tools"], "request {index}");
        assert_eq!(request["instructions"], sent["instructions"]);
        assert_eq!(request["prompt_cache_key"], sent["prompt_cache_key"]);
        assert_append_only(Wire::Responses.protocol(), &requests[index - 1], request).unwrap();
    }
    let usage = completed_requests(events, run);
    assert_eq!(usage.len(), requests.len());
    for index in before..requests.len() {
        assert!(
            usage[index].1 >= usage[index - 1].0,
            "request {index} reuses the prefix: {usage:?}"
        );
    }
    for diagnosis in &support::agent_diagnoses(events)[before..] {
        assert!(
            diagnosis.as_ref().unwrap().boundaries.is_empty(),
            "{diagnosis:?}"
        );
    }
    support::assert_no_unexpected_input(events);
}

#[tokio::test]
async fn a_new_run_offers_what_its_configuration_serves_and_earlier_runs_keep_their_offer() {
    let fixture = Fixture::new(vec![
        text_response("a1"),
        looker_call("b-looker"),
        delegate_call("b-alias", json!({"role": "multimodallooker"})),
        delegate_call("b-visual", json!({"role": "worker", "category": "visual"})),
        text_response("b1"),
        looker_call("a-looker"),
        text_response("a2"),
        looker_call("c-looker"),
        text_response("the child saw it"),
        text_response("c1"),
        text_response("b2"),
    ]);
    let storage = fixture.storage();
    let capable = fixture.config(true, true);
    let blind = fixture.config(false, false);
    let mut process = fixture.process(&capable, &storage);

    let a = process.start("a", chat()).await;
    process.live.replace(fixture.model(&blind, &process.bus));
    let b = process.start("b", chat()).await;
    assert!(
        children(&process.seen, &[a, b]).is_empty(),
        "a refused delegation creates no child"
    );
    // The earlier run still sends what it offered, and its looker is judged again at dispatch.
    process.send(a, "inspect").await;
    assert!(children(&process.seen, &[a, b]).is_empty());
    process.live.replace(fixture.model(&capable, &process.bus));
    let c = process.start("c", chat()).await;
    process.child_returns(c).await;
    let spawned = children(&process.seen, &[a, b, c]);
    assert_eq!(spawned.len(), 1, "the offered looker is delegated to");
    process.send(b, "again").await;

    let requests = fixture.requests();
    assert_eq!(requests.len(), 11);
    assert_eq!(offer(&requests[0]), ALL_OFFERED);
    assert_eq!(offer(&requests[1]), BOTH_HIDDEN);
    assert_eq!(
        branch(&requests[1], "reviewer"),
        branch(&requests[0], "reviewer")
    );
    for (request, call) in [(2, "b-looker"), (3, "b-alias"), (4, "b-visual")] {
        assert_refused(&requests[request], call);
        assert_eq!(requests[request]["tools"], requests[1]["tools"]);
    }
    assert_eq!(requests[5]["tools"], requests[0]["tools"]);
    assert_refused(&requests[6], "a-looker");
    assert_eq!(requests[6]["tools"], requests[0]["tools"]);
    assert_eq!(offer(&requests[7]), ALL_OFFERED);
    assert_eq!(requests[8]["model"], LOOKER);
    assert_eq!(requests[10]["tools"], requests[1]["tools"]);
    for run in [a, b, c] {
        process.cancel(run).await;
    }
}

#[tokio::test]
async fn an_offered_target_is_judged_by_the_model_of_the_projects_current_settings() {
    let fixture = Fixture::new(vec![
        text_response("parked"),
        text_response("restored"),
        looker_call("accepted"),
        text_response("the child saw it"),
        text_response("done"),
        text_response("restored again"),
        looker_call("refused"),
        text_response("done again"),
    ]);
    let root = fixture.directory.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let config = fixture.config(true, true);
    let bus = Arc::new(EventBus::new(16));
    let capable = fixture.model(&config, &bus);
    let blind = fixture.model(&fixture.config(false, false), &bus);
    let current = Arc::new(std::sync::Mutex::new(capable.clone()));
    let projects = || -> runtime::ProjectModelResolver {
        let (root, current) = (root.clone(), current.clone());
        Arc::new(move |path| (path == root).then(|| current.lock().unwrap().clone()))
    };
    let run_config = || RunConfig {
        project_root: Some(root.clone()),
        ..chat()
    };
    let select = |runtime: &AgentRuntime, model: &Arc<dyn AgentModel>| {
        *current.lock().unwrap() = model.clone();
        runtime.refresh_project_model(&root);
    };
    let storage = fixture.storage();
    let mut first = fixture.process_with_projects(&config, &storage, Some(projects()));
    let run = first.start(THREAD, run_config()).await;
    first.stop(run).await;

    // The restored loop holds a model that could not serve the looker it was offered; the
    // project's current one can.
    *current.lock().unwrap() = blind.clone();
    let mut second = fixture.process_with_projects(&config, &storage, Some(projects()));
    second.runtime.resume_chat(run, run_config()).unwrap();
    second.turn(run).await;
    second.send(run, "restored").await;
    select(&second.runtime, &capable);
    second.send(run, "inspect").await;
    second.child_returns(run).await;
    assert_eq!(children(&second.seen, &[run]).len(), 1);
    second.stop(run).await;

    // And the other way round: the loop holds a capable model, the project's current one is not.
    let mut third = fixture.process_with_projects(&config, &storage, Some(projects()));
    third.runtime.resume_chat(run, run_config()).unwrap();
    third.turn(run).await;
    third.send(run, "restored again").await;
    select(&third.runtime, &blind);
    third.send(run, "inspect again").await;
    assert!(children(&third.seen, &[run]).is_empty());

    let requests = fixture.requests();
    assert_eq!(offer(&requests[0]), ALL_OFFERED);
    assert!(result_of(&requests[4], "accepted").contains("the child saw it"));
    assert_eq!(requests[3]["model"], LOOKER);
    assert_refused(requests.last().unwrap(), "refused");
    for request in requests.iter().filter(|request| request["model"] == MODEL) {
        assert_eq!(request["tools"], requests[0]["tools"]);
    }
    third.cancel(run).await;
}

#[tokio::test]
async fn a_preview_shows_the_offer_a_new_run_would_get() {
    let fixture = Fixture::new(vec![text_response("parked")]);
    let storage = fixture.storage();
    let config = fixture.config(false, false);
    let mut process = fixture.process(&config, &storage);
    let request = || runtime::base_context::BaseContextRequest::new(Role::Orchestrator);
    let resolved = process
        .runtime
        .preview_base_context(request())
        .await
        .unwrap();
    let read_only = process
        .runtime
        .preview_base_context_read_only(request())
        .unwrap();
    let run = process.start(THREAD, chat()).await;
    let sent = &fixture.requests()[0];
    assert_eq!(offer(sent), BOTH_HIDDEN);
    for preview in [resolved, read_only] {
        let delegate = preview
            .tools
            .iter()
            .find(|tool| tool.name == "delegate")
            .unwrap();
        assert_eq!(
            delegate.input_schema["properties"]["target"],
            sent["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "delegate")
                .unwrap()["parameters"]["properties"]["target"]
        );
        let system: String = preview
            .sections
            .iter()
            .map(|section| section.text.as_str())
            .collect();
        assert!(system.contains("- Worker: "), "{system}");
        assert!(!system.contains("- MultimodalLooker: "));
    }
    process.cancel(run).await;
}

/// A later turn and a reload that would offer the looker keep the looker hidden.
#[tokio::test]
async fn a_hidden_looker_stays_hidden_over_later_turns_and_a_reload() {
    let fixture = Fixture::new(vec![
        text_response("first"),
        text_response("second"),
        text_response("after the reload"),
    ]);
    let storage = fixture.storage();
    let mut process = fixture.process(&fixture.config(false, true), &storage);
    let run = process.start(THREAD, chat()).await;
    process.send(run, "second").await;
    let capable = fixture.config(true, true);
    process.live.replace(fixture.model(&capable, &process.bus));
    process.runtime.reload_model_settings(&capable);
    process.send(run, "after the reload").await;

    let requests = fixture.requests();
    assert_eq!(offer(&requests[0]), LOOKER_HIDDEN);
    assert_continues(&requests, 1, &process.seen, run);
    process.cancel(run).await;
}

/// The new process restores the run from its saved history; its own settings would offer
/// `visual`.
#[tokio::test]
async fn a_cold_restart_keeps_visual_hidden() {
    let fixture = Fixture::new(vec![
        text_response("parked"),
        text_response("restored"),
        text_response("reuse"),
    ]);
    let storage = fixture.storage();
    let mut old = fixture.process(&fixture.config(true, false), &storage);
    let run = old.start(THREAD, chat()).await;
    old.stop(run).await;
    let mut seen = std::mem::take(&mut old.seen);
    drop(old);

    let mut new = fixture.process(&fixture.config(true, true), &storage);
    new.runtime.resume_chat(run, chat()).unwrap();
    new.turn(run).await;
    new.send(run, "restored").await;
    new.send(run, "reuse").await;
    seen.append(&mut new.seen);

    let requests = fixture.requests();
    assert_eq!(offer(&requests[0]), VISUAL_HIDDEN);
    assert_eq!(requests.len(), 3);
    assert_continues(&requests, 1, &seen, run);
    new.cancel(run).await;
}

/// A record saved with nothing hidden holds no marker, as a record of an earlier build: it is
/// restored with everything offered, although the new process could serve neither target.
#[tokio::test]
async fn a_record_without_markers_restores_with_every_target_offered() {
    let fixture = Fixture::new(vec![
        text_response("parked"),
        text_response("restored"),
        text_response("reuse"),
    ]);
    let storage = fixture.storage();
    let mut old = fixture.process(&fixture.config(true, true), &storage);
    let run = old.start(THREAD, chat()).await;
    old.stop(run).await;
    let mut seen = std::mem::take(&mut old.seen);
    drop(old);
    let saved = fixture.saved_descriptor(run);
    assert!(
        saved.keys().all(|key| !key.starts_with("hides_")),
        "{saved:?}"
    );

    let mut new = fixture.process(&fixture.config(false, false), &storage);
    new.runtime.resume_chat(run, chat()).unwrap();
    new.turn(run).await;
    new.send(run, "restored").await;
    new.send(run, "reuse").await;
    seen.append(&mut new.seen);

    let requests = fixture.requests();
    assert_eq!(offer(&requests[0]), ALL_OFFERED);
    assert_continues(&requests, 1, &seen, run);
    new.cancel(run).await;
}

#[tokio::test]
async fn a_saved_marker_of_any_value_hides_its_target_and_is_saved_as_it_was() {
    let fixture = Fixture::new(vec![
        text_response("parked"),
        text_response("restored"),
        text_response("reuse"),
    ]);
    let storage = fixture.storage();
    let mut old = fixture.process(&fixture.config(false, false), &storage);
    let run = old.start(THREAD, chat()).await;
    old.stop(run).await;
    let mut seen = std::mem::take(&mut old.seen);
    drop(old);
    let saved = fixture.saved_descriptor(run);
    assert_eq!(saved["hides_multimodal_looker"], json!(true));
    assert_eq!(saved["hides_worker_visual"], json!(true));
    fixture.edit_descriptor(&storage, run, |descriptor| {
        descriptor.insert("hides_multimodal_looker".into(), Value::Null);
        descriptor.insert("hides_worker_visual".into(), json!({}));
    });

    let mut new = fixture.process(&fixture.config(true, true), &storage);
    new.runtime.resume_chat(run, chat()).unwrap();
    new.turn(run).await;
    new.send(run, "restored").await;
    new.send(run, "reuse").await;
    assert_eq!(new.unreadable_markers(), [Some(run.to_string())]);
    seen.append(&mut new.seen);

    let requests = fixture.requests();
    assert_eq!(offer(&requests[0]), BOTH_HIDDEN);
    assert_continues(&requests, 1, &seen, run);
    let saved = fixture.saved_descriptor(run);
    assert_eq!(saved["hides_multimodal_looker"], Value::Null);
    assert_eq!(saved["hides_worker_visual"], json!({}));
    assert!(new.runtime.restore_diagnostics(run).unwrap().is_some());
    new.cancel(run).await;
}

/// A switch to another profile of the same model, then to another model: the run sends the
/// tools it started with.
#[tokio::test]
async fn a_model_switch_keeps_the_looker_hidden() {
    let fixture = Fixture::new(vec![
        text_response("parked"),
        text_response("same model"),
        text_response("same model reuse"),
        text_response("other model"),
        text_response("other model reuse"),
    ]);
    let storage = fixture.storage();
    let mut process = fixture.process(&fixture.config(false, true), &storage);
    let run = process.start(THREAD, chat()).await;
    let capable = fixture.config(true, true);
    process.live.replace(fixture.model(&capable, &process.bus));
    let preference = |profile: &str, model: &str| ModelPreference {
        profile: profile.into(),
        model: Some(model.into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    for (profile, model) in [("alternate", MODEL), ("local", OTHER)] {
        process
            .runtime
            .set_model_preference(run, Some(preference(profile, model)))
            .unwrap();
        process.send(run, "switched").await;
        process.send(run, "reuse").await;
    }

    let requests = fixture.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(offer(&requests[0]), LOOKER_HIDDEN);
    assert_eq!(requests[3]["model"], OTHER);
    for request in &requests {
        assert_eq!(request["tools"], requests[0]["tools"]);
    }
    let usage = completed_requests(&process.seen, run);
    for reuse in [2, 4] {
        assert_append_only(
            Wire::Responses.protocol(),
            &requests[reuse - 1],
            &requests[reuse],
        )
        .unwrap();
        assert!(usage[reuse].1 >= usage[reuse - 1].0, "{usage:?}");
    }
    support::assert_no_unexpected_input(&process.seen);
    process.cancel(run).await;
}

/// Stops `old` cleanly with `runs` (the root first) and cold boots them in a new process.
#[cfg(target_os = "linux")]
async fn cold_boot(
    fixture: &Fixture,
    old: Process,
    storage: storage::Storage,
    config: &Config,
    runs: &[(RunId, RunConfig)],
) -> (Process, storage::Storage) {
    use core_instance::{ConfigIdentity, Instance, LaunchGuard};
    let dirs = test_socket_dir::SplitDir::new();
    let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    let ids: Vec<_> = runs.iter().map(|(run, _)| *run).collect();
    let root = ids[0];
    let sealed = super::cold_chat::seal_runs(
        &old.runtime,
        &ids,
        &identity,
        &storage.handle(),
        "predecessor".into(),
    )
    .await;
    let manifest = &sealed.components[0].manifest_id;
    drop(old);
    storage.close();

    let storage = fixture.storage();
    let new = fixture.process(config, &storage);
    let launch = LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(Instance::acquire(&launch, dirs.sockets()).unwrap());
    let ownership = dirs.path().join("ownership");
    let database = &fixture.database.db_path;
    let leases =
        storage::shared_with_wait(database, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(database, &ownership)
        .unwrap();
    let boot = new
        .runtime
        .prepare_clean_cold_boot(
            instance
                .cold_boot_proof(sealed.metadata.old_epoch + 1)
                .unwrap(),
            startup.try_clone().unwrap(),
            &ownership,
            5,
        )
        .unwrap();
    let [seal] = new
        .runtime
        .inspect_clean_stop_seals(boot.storage_evidence())
        .unwrap()
        .try_into()
        .unwrap();
    let authority = || CurrentRecoveryAuthority {
        members: runs.iter().cloned().collect(),
    };
    let models = new.runtime.pin_recovery_models(&authority());
    let catalog = Arc::new(
        catalog::ModelCatalog::load_or_refresh(&test_support::model_catalog_dir())
            .await
            .unwrap(),
    );
    for run in &ids {
        models
            .model(*run)
            .unwrap()
            .publish_model_catalog(catalog.clone());
    }
    let projected = new
        .runtime
        .validate_clean_stop_component(
            boot.storage_evidence(),
            &seal,
            manifest,
            &authority(),
            &models,
            &BTreeMap::from([(root, THREAD.into())]),
        )
        .unwrap();
    assert!(!projected.is_empty());
    for member in &projected {
        assert!(!member.boundary, "{member:?}");
        assert_eq!(
            member.old_effective_fingerprint, member.new_effective_fingerprint,
            "the saved offer rebuilds the catalog the run was sent"
        );
    }

    new.runtime.adopt_clean_restart(boot, seal).unwrap();
    new.runtime.bind_thread_root(THREAD, root).unwrap();
    let plan = new.runtime.recovery_plan().unwrap();
    let [component] = plan.components.as_slice() else {
        panic!("{plan:?}")
    };
    let mut paused = new
        .runtime
        .prepare_component(component, startup, &ownership)
        .unwrap();
    new.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let reservation = new.runtime.reserve_automatic_activation(manifest).unwrap();
    let (mut restored, active) = new
        .runtime
        .activate_component(paused, authority(), reservation)
        .unwrap();
    active.release();
    let mut expected = ids.clone();
    restored.sort();
    expected.sort();
    assert_eq!(restored, expected);
    (new, storage)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_cold_boot_from_a_clean_stop_keeps_the_looker_hidden() {
    let fixture = Fixture::new(vec![
        text_response("parked"),
        text_response("restored"),
        text_response("reuse"),
    ]);
    let storage = fixture.storage();
    let mut old = fixture.process(&fixture.config(false, true), &storage);
    let run = old.start(THREAD, chat()).await;
    let mut seen = std::mem::take(&mut old.seen);

    let capable = fixture.config(true, true);
    let (mut new, _storage) = cold_boot(&fixture, old, storage, &capable, &[(run, chat())]).await;
    new.turn(run).await;
    new.send(run, "restored").await;
    new.send(run, "reuse").await;
    seen.append(&mut new.seen);

    let requests = fixture.requests();
    assert_eq!(offer(&requests[0]), LOOKER_HIDDEN);
    assert_eq!(requests.len(), 3);
    assert_continues(&requests, 1, &seen, run);
    new.cancel(run).await;
}

/// One claim of a parent whose markers are a canonical and an unreadable one, and a child whose
/// record has none: every run is restored, and the parent stays as it was sent.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_cold_boot_restores_a_claim_that_mixes_readable_unreadable_and_absent_markers() {
    let fixture = Fixture::new(vec![
        ScriptedResponse::tool_call(
            "child",
            MODEL,
            0,
            "child",
            "delegate",
            [
                json!({"target": {"role": "worker"}, "prompt": "wait", "interactive": true})
                    .to_string(),
            ],
        ),
        text_response("child parked"),
        text_response("parked"),
        text_response("resumed"),
        text_response("restored"),
        text_response("reuse"),
    ]);
    let storage = fixture.storage();
    let blind = fixture.config(false, false);
    let mut old = fixture.process(&blind, &storage);
    let parent = old.start(THREAD, chat()).await;
    old.child_returns(parent).await;
    let child: RunId = children(&old.seen, &[parent])
        .pop_first()
        .unwrap()
        .parse()
        .unwrap();
    old.stop(parent).await;
    fixture.edit_descriptor(&storage, parent, |descriptor| {
        descriptor.insert("hides_worker_visual".into(), json!(42));
    });
    old.runtime.resume_chat(parent, chat()).unwrap();
    old.turn(parent).await;
    old.send(parent, "resumed").await;
    let mut seen = std::mem::take(&mut old.seen);
    let saved = fixture.saved_descriptor(child);
    assert!(
        saved.keys().all(|key| !key.starts_with("hides_")),
        "{saved:?}"
    );

    let child_config = RunConfig {
        interactive: true,
        ..Default::default()
    };
    let capable = fixture.config(true, true);
    let (mut new, _storage) = cold_boot(
        &fixture,
        old,
        storage,
        &capable,
        &[(parent, chat()), (child, child_config)],
    )
    .await;
    new.turn(parent).await;
    new.send(parent, "restored").await;
    new.send(parent, "reuse").await;
    assert_eq!(new.unreadable_markers(), [Some(parent.to_string())]);
    seen.append(&mut new.seen);

    let saved = fixture.saved_descriptor(parent);
    assert_eq!(saved["hides_multimodal_looker"], json!(true));
    assert_eq!(saved["hides_worker_visual"], json!(42));
    let requests = fixture.requests();
    let parents: Vec<_> = requests
        .iter()
        .filter(|request| request["prompt_cache_key"] == requests[0]["prompt_cache_key"])
        .collect();
    assert_eq!(parents.len(), 5);
    assert_eq!(offer(parents[0]), BOTH_HIDDEN);
    for request in &parents {
        assert_eq!(request["tools"], parents[0]["tools"]);
    }
    for pair in parents.windows(2) {
        assert_append_only(Wire::Responses.protocol(), pair[0], pair[1]).unwrap();
    }
    support::assert_no_unexpected_input(&seen);
    new.cancel(parent).await;
}
