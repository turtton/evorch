//! A run whose configured reasoning effort a provider refuses before sending (the refusal path
//! is `ProviderClient::generation_refusal`) ends in an error that carries the reason, and it is
//! continued by changing what selects the effort:
//!
//! - a root: the thread's effort, in place;
//! - a delegated child: the role/category effort, then a message from its parent, in place;
//! - a final Reviewer (`review_basis`): the chain is frozen with the run, so a message never
//!   changes it and a new Reviewer is delegated instead;
//! - a child with its own `model_preference`: the saved selection outranks the role/category
//!   configuration, so it is delegated again with a supported effort.

use config::ChainEntryConfig;
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};

use super::fallback::fixture_with_efforts;
use super::sdk_recovery::{invocation, work};
use super::*;
use crate::compose::SwitchableModel;
use crate::{
    AgentRuntime, ModelPreference, ModelPreferenceUpdate, ReviewBasis, Role, RunConfig, RunId,
};

const REFUSED: &str = "xhigh";

/// Refuses exactly one effort before anything is sent, and answers everything else.
pub(super) struct EffortRefuser;

#[async_trait]
impl ProviderClient for EffortRefuser {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: false,
            tool_use: true,
            reasoning: false,
        }
    }

    async fn supports_tool_choice_none(&self, _request: &ChatRequest) -> bool {
        true
    }

    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        (request.reasoning_effort.as_deref() == Some(REFUSED))
            .then(|| format!("effort {REFUSED:?} is not supported by this model"))
    }

    async fn send(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        Ok(response())
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        Err(ProviderError::Request("stream unsupported".to_string()))
    }
}

/// What a provider was sent, in order.
type Sent = Arc<Mutex<Vec<ChatRequest>>>;

/// [`EffortRefuser`] that also keeps the requests it is sent, so that a test can read the history
/// the provider receives after a run is continued.
struct Recorder(Sent);

#[async_trait]
impl ProviderClient for Recorder {
    fn capabilities(&self) -> ProviderCapabilities {
        EffortRefuser.capabilities()
    }

    async fn supports_tool_choice_none(&self, request: &ChatRequest) -> bool {
        EffortRefuser.supports_tool_choice_none(request).await
    }

    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        EffortRefuser.generation_refusal(request)
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.0.lock().unwrap().push(request.clone());
        EffortRefuser.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        EffortRefuser.stream(auth, request).await
    }
}

/// A routed model whose worker role carries `role_effort`, on a client that refuses `REFUSED`.
fn model(role_effort: Option<&str>) -> RoutedModel {
    model_recording(role_effort).0
}

/// [`model`], with what its provider is sent.
fn model_recording(role_effort: Option<&str>) -> (RoutedModel, Sent) {
    let sent = Sent::default();
    (model_with(role_effort, &sent), sent)
}

/// [`model`] whose provider records into `sent`: a reload that keeps the record.
fn model_with(role_effort: Option<&str>, sent: &Sent) -> RoutedModel {
    let (mut model, _) = fixture_with_efforts(vec![None], &[role_effort]);
    model.providers.get_mut("profile-0").unwrap().client = Arc::new(Recorder(Arc::clone(sent)));
    model.verification = tokio::sync::OnceCell::new_with(Some(BTreeMap::from([(
        "profile-0".to_owned(),
        Ok(vec!["model-0".to_owned()]),
    )])));
    model
}

/// The text of the conversation the provider was sent last: `(role, text)` per message.
fn last_history(sent: &Sent) -> Vec<(String, String)> {
    let sent = sent.lock().unwrap();
    sent.last()
        .expect("the provider was sent a request")
        .messages
        .iter()
        .map(|message| {
            let text = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            (format!("{:?}", message.role), text)
        })
        .collect()
}

/// Whether the history holds `texts` in this order, each in a message of its own.
fn holds_in_order(history: &[(String, String)], texts: &[&str]) -> bool {
    let mut rest = history.iter();
    texts
        .iter()
        .all(|wanted| rest.any(|(_, text)| text.contains(wanted)))
}

fn selection(effort: &str) -> ModelPreference {
    ModelPreference {
        profile: "profile-0".into(),
        model: Some("model-0".into()),
        reasoning_effort: Some(effort.into()),
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

fn entry(effort: &str) -> ChainEntryConfig {
    ChainEntryConfig::with_effort("route-0", effort)
}

fn reviewer(run: &str, effort: &str) -> AgentInvocationContext {
    AgentInvocationContext {
        review_basis: Some(ReviewBasis {
            worker: RunId::new(1),
            models: vec![entry(effort)],
        }),
        ..invocation(run)
    }
}

async fn run_of(
    model: &RoutedModel,
    invocation: &AgentInvocationContext,
    role: Role,
) -> Result<ChatResponse, RuntimeError> {
    model.complete(invocation, role, &work(), &[]).await
}

fn refusal(result: Result<ChatResponse, RuntimeError>) -> String {
    match result {
        Err(RuntimeError::Model { reason }) => reason,
        other => panic!("a refusal was expected: {other:?}"),
    }
}

// Given: a final Reviewer whose frozen `review_models` effort the provider refuses
// When: the role configuration is reloaded with a supported effort and the same Reviewer is
//       asked again; then a new Reviewer is delegated with the new basis
// Then: the saved basis still decides, so the same refusal comes back; the new basis completes
#[tokio::test]
async fn a_final_reviewers_effort_is_frozen_with_its_basis_and_a_new_reviewer_takes_the_new_one() {
    let before = model(Some("low"));
    let refused = reviewer("review-1", REFUSED);
    assert!(refusal(run_of(&before, &refused, Role::Reviewer).await).contains(REFUSED));

    // The reload: the role's own chain now carries a supported effort.
    let mut after = model(Some("high"));
    after.agents.reviewer.base.models = vec![entry("high")];
    assert!(refusal(run_of(&after, &refused, Role::Reviewer).await).contains(REFUSED));

    let fresh = reviewer("review-2", "high");
    run_of(&after, &fresh, Role::Reviewer).await.unwrap();
}

// Given: a child with its own `model_preference` that the provider refuses
// When: the role configuration is reloaded with a supported effort and the child is asked again
// Then: the saved selection outranks the role configuration and is refused again; a new child with
//       a supported selection completes
#[tokio::test]
async fn an_explicit_selection_outranks_role_configuration() {
    let refused = AgentInvocationContext {
        model_preference: Some(selection(REFUSED)),
        ..invocation("own-1")
    };
    let before = model(Some("low"));
    assert!(refusal(run_of(&before, &refused, Role::Worker).await).contains(REFUSED));
    let after = model(Some("high"));
    assert!(refusal(run_of(&after, &refused, Role::Worker).await).contains(REFUSED));

    let fresh = AgentInvocationContext {
        model_preference: Some(selection("high")),
        ..invocation("own-2")
    };
    run_of(&after, &fresh, Role::Worker).await.unwrap();
}

struct World {
    runtime: AgentRuntime,
    live: SwitchableModel,
    bus: Arc<EventBus>,
    _directory: tempfile::TempDir,
    _storage: storage::Storage,
}

fn world(model: RoutedModel) -> World {
    let directory = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: directory.path().join("reasoning.sqlite3"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let live = SwitchableModel::new(Arc::new(model));
    let bus = Arc::new(EventBus::new(256));
    let runtime = AgentRuntime::new(
        Arc::clone(&bus),
        Arc::new(tools::ToolExecutor::new(Arc::clone(&bus))),
        Arc::new(live.clone()),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    World {
        runtime,
        live,
        bus,
        _directory: directory,
        _storage: storage,
    }
}

/// The first phase `run` reaches that is a stop for the moment: waiting for input, done or failed.
async fn settled(events: &mut event_bus::EventReceiver, run: RunId) -> AgentRunPhase {
    loop {
        let event = events.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            event.kind
            && run_id == run.to_string()
            && matches!(
                to,
                AgentRunPhase::Waiting | AgentRunPhase::Done | AgentRunPhase::Error
            )
        {
            return to;
        }
    }
}

fn chat(selection: Option<ModelPreference>) -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        model_preference: selection,
        ..RunConfig::default()
    }
}

// Given: an interactive root on an effort the provider refuses
// When: the thread's effort is changed to a supported one with a new input
// Then: the same run is refused first (it ends in an error), then continues in place and answers;
//       after an answer, a later refused input behaves the same
#[tokio::test]
async fn a_root_continues_in_place_after_its_effort_is_changed() {
    let (model, sent) = model_recording(None);
    let world = world(model);
    let mut events = world.bus.subscribe();
    let root = world.runtime.delegate_background(
        Role::Worker,
        "goal".into(),
        chat(Some(selection(REFUSED))),
    );
    assert_eq!(settled(&mut events, root).await, AgentRunPhase::Error);

    let continued = world
        .runtime
        .continue_goal_with_model_update(
            root,
            "again".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(selection("high")),
        )
        .unwrap();
    assert_eq!(continued, root, "the same run");
    assert_eq!(settled(&mut events, root).await, AgentRunPhase::Waiting);
    // The provider is sent the refused turn's input together with the new one.
    let history = last_history(&sent);
    assert!(holds_in_order(&history, &["goal", "again"]), "{history:?}");

    // After an answer: the next input selects the refused effort, then a supported one again.
    world
        .runtime
        .continue_goal_with_model_update(
            root,
            "u2".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(selection(REFUSED)),
        )
        .unwrap();
    assert_eq!(settled(&mut events, root).await, AgentRunPhase::Error);
    let continued = world
        .runtime
        .continue_goal_with_model_update(
            root,
            "u3".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(selection("high")),
        )
        .unwrap();
    assert_eq!(continued, root);
    assert_eq!(settled(&mut events, root).await, AgentRunPhase::Waiting);
    // Prior input, the answer given, the refused input and the new input are all still there.
    let history = last_history(&sent);
    assert!(
        holds_in_order(&history, &["goal", "again", "done", "u2", "u3"]),
        "{history:?}"
    );
}

// Given: a delegated child that answered, then has its role effort set to one the provider refuses
// When: its parent messages it (it ends in an error), the role effort is reloaded as supported and
//       the parent messages it again
// Then: the same run is restored from the error and the provider is sent everything: the input it
//       had, its answer, the refused message and the new message
#[tokio::test]
async fn a_delegated_child_keeps_its_history_across_a_refusal() {
    let (first, sent) = model_recording(Some("low"));
    let world = world(first);
    let mut events = world.bus.subscribe();
    let parent = world.runtime.delegate_background(
        Role::Orchestrator,
        "parent".into(),
        RunConfig {
            model_preference: Some(selection("low")),
            ..RunConfig::default()
        },
    );
    world.runtime.wait(parent).await.unwrap();
    let child = world
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "child-goal", RunConfig::default())
        .unwrap();
    assert_eq!(settled(&mut events, child).await, AgentRunPhase::Done);

    let message = |text: &str| {
        world
            .runtime
            .send_agent_message(parent, child, event_bus::AgentMessageKind::Send, text, None)
            .unwrap();
    };
    // The role's effort is now refused: the message ends the child in an error.
    world
        .live
        .replace(Arc::new(model_with(Some(REFUSED), &sent)));
    message("refused-message");
    assert_eq!(settled(&mut events, child).await, AgentRunPhase::Error);

    world
        .live
        .replace(Arc::new(model_with(Some("high"), &sent)));
    message("retry-message");
    assert_eq!(settled(&mut events, child).await, AgentRunPhase::Done);
    let history = last_history(&sent);
    assert!(
        holds_in_order(
            &history,
            &["child-goal", "done", "refused-message", "retry-message"]
        ),
        "{history:?}"
    );
}

// Given: a parent, a child whose role effort the provider refuses, and an unrelated run
// When: the role configuration is reloaded with a supported effort and the parent messages the child
// Then: the child ends in an error first; the unrelated run completes; after the reload the same
//       child run is restored by the message and completes
#[tokio::test]
async fn a_delegated_child_continues_in_place_after_the_role_effort_is_changed() {
    let world = world(model(Some(REFUSED)));
    let mut events = world.bus.subscribe();
    let parent = world.runtime.delegate_background(
        Role::Orchestrator,
        "parent".into(),
        RunConfig {
            model_preference: Some(selection("low")),
            ..RunConfig::default()
        },
    );
    world.runtime.wait(parent).await.unwrap();
    let child = world
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(settled(&mut events, child).await, AgentRunPhase::Error);

    // Another run is not affected.
    let other = world.runtime.delegate_background(
        Role::Worker,
        "other".into(),
        RunConfig {
            model_preference: Some(selection("low")),
            ..RunConfig::default()
        },
    );
    assert_eq!(
        world.runtime.wait(other).await.unwrap(),
        AgentRunPhase::Done
    );

    world.live.replace(Arc::new(model(Some("high"))));
    world
        .runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            "retry",
            None,
        )
        .unwrap();
    assert_eq!(settled(&mut events, child).await, AgentRunPhase::Done);
}

// Given: a parent and a child with its own `model_preference` the provider refuses, and a final
//        Reviewer child whose frozen basis it refuses
// When: the role configuration is reloaded with a supported effort and the parent messages each
// Then: both are restored by the message from their saved choice and refused again (same run, same
//       reason); a new child with a supported choice and a new Reviewer with a supported basis
//       complete
#[tokio::test]
async fn saved_selections_survive_a_reload_and_a_new_child_replaces_the_refused_one() {
    let world = world(model(Some("low")));
    let mut events = world.bus.subscribe();
    let parent = world.runtime.delegate_background(
        Role::Orchestrator,
        "parent".into(),
        RunConfig {
            model_preference: Some(selection("low")),
            ..RunConfig::default()
        },
    );
    world.runtime.wait(parent).await.unwrap();
    let own = world
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            "own",
            RunConfig {
                model_preference: Some(selection(REFUSED)),
                ..RunConfig::default()
            },
        )
        .unwrap();
    assert_eq!(settled(&mut events, own).await, AgentRunPhase::Error);
    let review = world
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Reviewer,
            "review",
            RunConfig {
                review_basis: Some(ReviewBasis {
                    worker: own,
                    models: vec![entry(REFUSED)],
                }),
                ..RunConfig::default()
            },
        )
        .unwrap();
    assert_eq!(settled(&mut events, review).await, AgentRunPhase::Error);

    let mut reloaded = model(Some("high"));
    reloaded.agents.reviewer.base.models = vec![entry("high")];
    world.live.replace(Arc::new(reloaded));
    for run in [own, review] {
        world
            .runtime
            .send_agent_message(
                parent,
                run,
                event_bus::AgentMessageKind::Send,
                "retry",
                None,
            )
            .unwrap();
        assert_eq!(
            settled(&mut events, run).await,
            AgentRunPhase::Error,
            "{run}"
        );
    }

    let own = world
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            "own again",
            RunConfig {
                model_preference: Some(selection("high")),
                ..RunConfig::default()
            },
        )
        .unwrap();
    assert_eq!(settled(&mut events, own).await, AgentRunPhase::Done);
    let review = world
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Reviewer,
            "review again",
            RunConfig {
                review_basis: Some(ReviewBasis {
                    worker: own,
                    models: vec![entry("high")],
                }),
                ..RunConfig::default()
            },
        )
        .unwrap();
    assert_eq!(settled(&mut events, review).await, AgentRunPhase::Done);
}
