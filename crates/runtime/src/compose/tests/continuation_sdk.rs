//! Where the continuation of a finished run goes, asked of the real router (ADR 0048): the
//! backend of the profile the request resolves to, from the run's saved choices, never the
//! profile name and never the member the run happened to pin. Three profiles: two SDK ones
//! (`sdk-a`, `sdk-b`, each saved with the run as it is at admission) and a plain `native` one.

use config::SubscriptionBackend::AgentSdk;
use routing::factory::SubscriptionClients;

use super::*;
use crate::compose::backend::FIRST_SDK_END_PIN_CHAIN;

type Requests = Arc<Mutex<Vec<ChatRequest>>>;
type Sent = BTreeMap<&'static str, Requests>;

const NAMES: [&str; 3] = ["sdk-a", "sdk-b", "native"];

fn count(sent: &Sent, name: &str) -> usize {
    sent[name]
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
}

fn counts(sent: &Sent) -> Vec<usize> {
    NAMES.iter().map(|name| count(sent, name)).collect()
}

/// A model whose role default goes to `default` and whose `quick` category goes to `quick`.
fn fixture(default: &str, quick: &str) -> (RoutedModel, Sent) {
    let mut catalog = ModelCatalog::new();
    let mut profiles = Vec::new();
    let mut providers = BTreeMap::new();
    let mut sent = Sent::new();
    for name in NAMES {
        let model_id = format!("model-{name}");
        let mut plain = profile(&model_id, &[&model_id]);
        plain.name = name.to_owned();
        catalog.merge_discovered(plain.models.clone());
        profiles.push(plain.clone());
        let requests: Requests = Arc::default();
        let client = || -> Arc<dyn providers::ProviderClient> {
            Arc::new(StubClient {
                result: Ok(response()),
                requests: Arc::clone(&requests),
            })
        };
        let mut composed = plain;
        let subscription = name.starts_with("sdk").then(|| {
            composed.provider_type = ProviderType::AnthropicSubscription;
            composed.new_run_backend = Some(AgentSdk);
            composed.backend_explicit = true;
            SubscriptionClients {
                native: client(),
                sdk: client(),
            }
        });
        providers.insert(
            name.to_owned(),
            ComposedProvider {
                profile: composed,
                client: client(),
                auth: ProviderAuth::new("secret-never-rendered"),
                subscription,
            },
        );
        sent.insert(name, requests);
    }
    let candidate = |profile: &str| RouteCandidateConfig {
        profile: profile.to_owned(),
        model: None,
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    let router = Router::new(
        profiles,
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([
                ("worker".to_owned(), vec![candidate(default)]),
                ("worker-quick".to_owned(), vec![candidate(quick)]),
            ]),
        },
        catalog,
    )
    .expect("valid continuation fixture");
    let mut agents = config::AgentsConfig::default();
    agents.worker.categories.insert(
        "quick".into(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("worker-quick")],
            ..Default::default()
        }
        .into(),
    );
    let verified = providers
        .iter()
        .map(|(name, provider)| (name.clone(), Ok(provider.profile.models.clone())))
        .collect();
    let model = RoutedModel::new(ComposedProviders { router, providers }, agents);
    model.verification.set(verified).unwrap();
    (model, sent)
}

fn preference(profile: &str) -> crate::ModelPreference {
    crate::ModelPreference {
        profile: profile.to_owned(),
        model: None,
        speed: Default::default(),
        daybreak: Default::default(),
        reasoning_effort: None,
    }
}

fn invocation(run: &str, category: Option<&str>, selected: Option<&str>) -> AgentInvocationContext {
    AgentInvocationContext {
        run_id: run.to_owned(),
        category: category.map(str::to_owned),
        model_preference: selected.map(preference),
        purpose: event_bus::RequestPurpose::Agent,
        ..Default::default()
    }
}

async fn send(
    model: &RoutedModel,
    run: &str,
    category: Option<&str>,
    selected: Option<&str>,
) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &invocation(run, category, selected),
            Role::Worker,
            &[Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "work".to_owned(),
                }],
            }],
            &[],
        )
        .await
}

/// The pins `run` saves after it was admitted (every SDK profile's choice fixed) and answered
/// through `category` and `selected`, plus the record of the SDK having answered in it.
async fn saved_after(
    model: &RoutedModel,
    run: &str,
    category: Option<&str>,
    selected: Option<&str>,
    answered_on: &str,
) -> Vec<crate::RoutePinRecord> {
    model.pin_new_run_backends(run);
    send(model, run, category, selected).await.unwrap();
    let mut pins = model.route_pins(run);
    pins.push(crate::RoutePinRecord {
        chain: FIRST_SDK_END_PIN_CHAIN.to_owned(),
        position: 2,
        profile: answered_on.to_owned(),
        model: String::new(),
        attributes: Default::default(),
    });
    pins
}

/// Whether a continuation of `run` with the given request goes to an SDK profile, with nothing
/// pinned or created on the model, for a run or a new ID.
fn asks(
    model: &RoutedModel,
    run: &str,
    pins: &[crate::RoutePinRecord],
    category: Option<&str>,
    selected: Option<&str>,
) -> Result<bool, RuntimeError> {
    let before = model.route_pins(run);
    let result =
        model.continuation_uses_sdk(&invocation(run, category, selected), Role::Worker, pins);
    assert_eq!(model.route_pins(run), before, "nothing is pinned for {run}");
    result
}

// Given: a run that began on an explicit SDK profile (so it pinned no member of its role chain),
//        whose role default is not on the SDK
// When: its continuation is asked about for the role default, each explicit choice, and an
//       unknown profile
// Then: only a choice that resolves to an SDK profile is on the SDK, whichever SDK profile it is:
//       a second SDK profile is judged by its own saved backend, not by being a different name
#[tokio::test]
async fn a_continuation_is_judged_by_where_it_resolves_not_by_the_run_s_pins() {
    let (model, sent) = fixture("native", "native");
    let pins = saved_after(&model, "run", None, Some("sdk-a"), "sdk-a").await;
    assert!(
        pins.iter().all(|pin| pin.chain != "worker"),
        "an explicit choice pins no member: {pins:?}"
    );
    let before = counts(&sent);

    assert!(!asks(&model, "run", &pins, None, None).unwrap());
    assert!(!asks(&model, "run", &pins, None, Some("native")).unwrap());
    assert!(asks(&model, "run", &pins, None, Some("sdk-a")).unwrap());
    assert!(asks(&model, "run", &pins, None, Some("sdk-b")).unwrap());
    assert!(asks(&model, "run", &pins, None, Some("missing")).is_err());

    assert_eq!(counts(&sent), before, "asking sends nothing");
}

// Given: an SDK run saved with its role default now going to the plain profile
// When: the run is continued for real with no explicit choice
// Then: the request reaches the plain client, never an SDK one
#[tokio::test]
async fn returning_to_the_role_default_continues_on_the_plain_profile() {
    let (model, sent) = fixture("native", "native");
    let pins = saved_after(&model, "run", None, Some("sdk-a"), "sdk-a").await;
    assert_eq!(counts(&sent), [1, 0, 0]);
    assert!(!asks(&model, "run", &pins, None, None).unwrap());

    send(&model, "run", None, None).await.unwrap();

    assert_eq!(counts(&sent), [1, 0, 1]);
}

// Given: runs that answered on an SDK profile and later on the plain one
// When: the continuation is asked about for the role default and for each SDK profile
// Then: the plain role default is not on the SDK, and the history having an SDK answer does not
//       make it so
#[tokio::test]
async fn a_run_that_answered_on_the_plain_profile_since_continues_there() {
    let (model, _) = fixture("native", "native");
    let mut pins = saved_after(&model, "run", None, Some("sdk-a"), "sdk-a").await;
    send(&model, "run", None, Some("native")).await.unwrap();
    pins.extend(model.route_pins("run"));

    assert!(!asks(&model, "run", &pins, None, None).unwrap());
    assert!(asks(&model, "run", &pins, None, Some("sdk-a")).unwrap());
}

// Given: models whose role default and `quick` category go to different profiles, in each
//        direction, with a run that answered on the SDK through the other one
// When: the continuation is asked about with each category
// Then: the category of the request being sent decides, not the one the run was saved with
#[tokio::test]
async fn the_category_of_the_continuation_decides() {
    for (default, quick) in [("sdk-a", "native"), ("native", "sdk-a")] {
        let (model, _) = fixture(default, quick);
        let (answered_through, other) = if default == "sdk-a" {
            (None, Some("quick"))
        } else {
            (Some("quick"), None)
        };
        let pins = saved_after(&model, "run", answered_through, None, "sdk-a").await;

        assert!(
            asks(&model, "run", &pins, answered_through, None).unwrap(),
            "{default}/{quick}: the category it answered through"
        );
        assert!(
            !asks(&model, "run", &pins, other, None).unwrap(),
            "{default}/{quick}: the other category"
        );
    }
}

// Given: a run that answered on an SDK profile
// When: a new run ID would continue it, with the role default, the same SDK profile and another
// Then: the new ID is judged as a fresh one that inherits the saved pins (and no session or
//       health state of the original), and nothing is created for it
#[tokio::test]
async fn a_new_run_id_is_judged_without_the_original_runs_state() {
    let (model, _) = fixture("native", "native");
    let pins = saved_after(&model, "run", None, Some("sdk-a"), "sdk-a").await;
    let fresh = "run:new-run";

    assert!(!asks(&model, fresh, &pins, None, None).unwrap());
    assert!(asks(&model, fresh, &pins, None, Some("sdk-a")).unwrap());
    assert!(asks(&model, fresh, &pins, None, Some("sdk-b")).unwrap());
    assert!(model.route_pins(fresh).is_empty());
    assert!(model.existing_run_health(fresh).is_none());
}

mod runtime {
    //! The same decisions through a real runtime: where a finished run's continuation is
    //! accepted, and that a refused one registers and sends nothing.

    use super::*;
    use crate::{RunConfig, RunId};

    struct Harness {
        runtime: crate::AgentRuntime,
        model: Arc<RoutedModel>,
        sent: Sent,
        bus: Arc<EventBus>,
        _directory: tempfile::TempDir,
        _storage: storage::Storage,
    }

    fn harness(default: &str, quick: &str) -> Harness {
        let directory = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: directory.path().join("continuation.sqlite3"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (model, sent) = fixture(default, quick);
        let model = Arc::new(model);
        let bus = Arc::new(EventBus::new(128));
        let runtime = crate::AgentRuntime::new(
            Arc::clone(&bus),
            Arc::new(tools::ToolExecutor::new(Arc::clone(&bus))),
            model.clone(),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        Harness {
            runtime,
            model,
            sent,
            bus,
            _directory: directory,
            _storage: storage,
        }
    }

    impl Harness {
        async fn finished(&self, category: Option<&str>, selected: Option<&str>) -> RunId {
            let run = self.runtime.delegate_background(
                Role::Worker,
                "original".into(),
                RunConfig {
                    category: category.map(str::to_owned),
                    model_preference: selected.map(preference),
                    ..RunConfig::default()
                },
            );
            assert_eq!(
                self.runtime.wait(run).await.unwrap(),
                event_bus::AgentRunPhase::Done
            );
            run
        }

        /// Sends a follow-up and, when it is accepted, waits for the turn it starts to complete
        /// (a continued chat run stays open, so it never reaches a terminal phase).
        async fn follow_up(
            &self,
            run: RunId,
            category: Option<&str>,
            update: crate::ModelPreferenceUpdate,
        ) -> Result<RunId, RuntimeError> {
            let mut events = self.bus.subscribe();
            let result = self.runtime.continue_goal_with_model_update(
                run,
                "again".into(),
                RunConfig {
                    category: category.map(str::to_owned),
                    ..RunConfig::default()
                },
                update,
            );
            if result.is_ok() {
                loop {
                    let event = events.recv().await.unwrap();
                    if let event_bus::EventKind::Lifecycle(
                        event_bus::LifecycleEvent::TurnCompleted { run_id, .. },
                    ) = event.kind
                        && run_id == run.to_string()
                    {
                        break;
                    }
                }
            }
            result
        }
    }

    fn refused(result: &Result<RunId, RuntimeError>) -> bool {
        match result {
            Err(RuntimeError::RunRestoreFailed {
                reason: crate::RunRestoreFailure::UnsupportedConfig(reason),
                ..
            }) => {
                assert!(reason.contains("new run or thread"), "{reason}");
                true
            }
            Ok(_) => false,
            other => panic!("unexpected result {other:?}"),
        }
    }

    // Given: a finished run that began on an explicit SDK profile (its session is gone), and a
    //        role default that is not on the SDK
    // When: it is continued with the role default, with the same profile and with another SDK
    //       profile
    // Then: the role default continues and is sent to the plain client; both SDK profiles are
    //       refused with the reason before anything is sent, registered or pinned
    #[tokio::test]
    async fn a_finished_sdk_run_continues_only_where_it_leaves_the_sdk() {
        use crate::ModelPreferenceUpdate::{Explicit, RoleDefault};
        let harness = harness("native", "native");
        let run = harness.finished(None, Some("sdk-a")).await;
        assert_eq!(counts(&harness.sent), [1, 0, 0]);
        let pins = harness.model.route_pins(&run.to_string());
        let runs = crate::runtime::lock_runs(&harness.runtime.shared.runs).len();

        for profile in ["sdk-b", "sdk-a"] {
            let result = harness
                .follow_up(run, None, Explicit(Box::new(preference(profile))))
                .await;
            assert!(refused(&result), "{profile}: {result:?}");
        }
        assert_eq!(counts(&harness.sent), [1, 0, 0], "nothing was sent");
        assert_eq!(harness.model.route_pins(&run.to_string()), pins);
        assert_eq!(
            crate::runtime::lock_runs(&harness.runtime.shared.runs).len(),
            runs
        );

        let result = harness.follow_up(run, None, RoleDefault).await;
        assert!(!refused(&result), "{result:?}");
        assert_eq!(counts(&harness.sent), [1, 0, 1]);
    }

    // Given: a finished SDK run on a model whose role default and `quick` category go to
    //        different profiles, in each direction
    // When: the follow-up arrives with the category of the run, and with the other one (as a CLI
    //       and a web client may send)
    // Then: the one that resolves to the SDK is refused, the other continues on the plain client
    #[tokio::test]
    async fn the_category_of_the_follow_up_decides_whether_it_is_refused() {
        use crate::ModelPreferenceUpdate::Keep;
        for (default, quick, started, to_sdk, elsewhere) in [
            ("sdk-a", "native", None, None, Some("quick")),
            ("native", "sdk-a", Some("quick"), Some("quick"), None),
        ] {
            let harness = harness(default, quick);
            let run = harness.finished(started, None).await;
            assert_eq!(count(&harness.sent, "sdk-a"), 1, "{default}/{quick}");

            let result = harness.follow_up(run, to_sdk, Keep).await;
            assert!(refused(&result), "{default}/{quick}: {result:?}");
            assert_eq!(count(&harness.sent, "sdk-a"), 1);

            let result = harness.follow_up(run, elsewhere, Keep).await;
            assert!(!refused(&result), "{default}/{quick}: {result:?}");
            assert_eq!(
                (
                    count(&harness.sent, "sdk-a"),
                    count(&harness.sent, "native")
                ),
                (1, 1),
                "{default}/{quick}"
            );
        }
    }
}
