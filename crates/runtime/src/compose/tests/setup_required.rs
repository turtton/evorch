//! A member whose backend is not set up refuses the run that uses it, before anything is sent
//! and without moving to another member. Each route to a first request has one expected result;
//! the plain providers of the route are healthy and must see no request.

use std::sync::atomic::{AtomicBool, Ordering};

use config::SubscriptionBackend::AgentSdk;
use routing::factory::SubscriptionClients;

use super::generation_refusal::{observe, switch_to, watch};
use super::unavailable_member::{
    BUILD_FAILED, Kind, assert_passed_by, build, not_set_up, warnings,
};
use super::*;
use crate::{ModelPreference, ProviderCapacity, ReviewBasis, RunId};

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

/// The resident SDK client of a profile; it is set up while `ready` is true.
struct Sdk {
    ready: Arc<AtomicBool>,
    inner: StubClient,
}

#[async_trait]
impl ProviderClient for Sdk {
    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    fn setup_readiness(&self) -> Result<(), providers::SetupProblem> {
        if self.ready.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(providers::SetupProblem {
                reason: "this profile is not set up".into(),
            })
        }
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.inner.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.inner.stream(auth, request).await
    }
}

pub(super) struct Fixture {
    pub(super) model: RoutedModel,
    pub(super) ready: Arc<AtomicBool>,
    pub(super) sdk: Requests,
    pub(super) plain: Vec<Requests>,
}

impl Fixture {
    fn plain_sent(&self) -> usize {
        self.plain
            .iter()
            .map(|requests| requests.lock().unwrap().len())
            .sum()
    }
}

/// A route `[profile-0, profile-1, profile-2]` in which `profile-{sdk_at}` is a Claude
/// subscription profile with an SDK client, and the others are plain providers.
pub(super) fn fixture(
    sdk_at: usize,
    sdk_ready: bool,
    capacity: Option<&ProviderCapacity>,
) -> Fixture {
    let (mut model, recordings) = super::fallback::fixture(vec![None, None, None]);
    let ready = Arc::new(AtomicBool::new(sdk_ready));
    let sdk: Requests = Arc::default();
    let sdk_client: Arc<dyn ProviderClient> = Arc::new(Sdk {
        ready: Arc::clone(&ready),
        inner: StubClient {
            result: Ok(response()),
            requests: Arc::clone(&sdk),
        },
    });
    let provider = model
        .providers
        .get_mut(&format!("profile-{sdk_at}"))
        .unwrap();
    provider.profile.provider_type = ProviderType::AnthropicSubscription;
    provider.profile.new_run_backend = Some(AgentSdk);
    provider.subscription = Some(SubscriptionClients {
        sdk: Arc::clone(&sdk_client),
    });
    provider.client = sdk_client;
    let mut catalog = model.router.catalog().clone();
    for index in 0..3 {
        let mut entry = catalog.get(&format!("model-{index}")).unwrap().clone();
        entry.capabilities.tool_calling = true;
        catalog.merge_models_dev(vec![entry]);
    }
    let routing = RoutingConfig {
        routes: BTreeMap::from([(
            "worker".into(),
            (0..3)
                .map(|index| RouteCandidateConfig {
                    profile: format!("profile-{index}"),
                    model: None,
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                })
                .collect(),
        )]),
        ..Default::default()
    };
    model.router = Router::new(
        model
            .providers
            .values()
            .map(|provider| provider.profile.clone())
            .collect(),
        &routing,
        catalog,
    )
    .unwrap();
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    model.verification = tokio::sync::OnceCell::new_with(Some(
        model
            .providers
            .iter()
            .map(|(name, provider)| (name.clone(), Ok(provider.profile.models.clone())))
            .collect(),
    ));
    let model = match capacity {
        Some(capacity) => model.with_capacity(capacity.clone()),
        None => model,
    };
    Fixture {
        model,
        ready,
        sdk,
        plain: recordings
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != sdk_at)
            .map(|(_, requests)| requests)
            .collect(),
    }
}

pub(super) fn stop_rule(profile: &str) -> ProviderCapacity {
    let mut config = config::Config::default();
    config.providers.insert(
        profile.into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    let capacity = ProviderCapacity::from_config(&config);
    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(
        version,
        [(profile.to_owned(), "quota 92% ≥ 90%".to_owned())].into()
    ));
    capacity
}

fn invocation(run: &str) -> AgentInvocationContext {
    AgentInvocationContext {
        run_id: run.into(),
        ..Default::default()
    }
}

pub(super) fn review(run: &str) -> AgentInvocationContext {
    AgentInvocationContext {
        run_id: run.into(),
        review_basis: Some(ReviewBasis {
            worker: RunId::new(1),
            models: vec![config::ChainEntryConfig {
                route: "worker".into(),
                ..Default::default()
            }],
        }),
        ..Default::default()
    }
}

pub(super) fn preference(profile: &str) -> Option<ModelPreference> {
    Some(ModelPreference {
        profile: profile.into(),
        model: None,
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    })
}

/// The profile a setup refusal names.
pub(super) fn refused(error: &RuntimeError) -> &str {
    let RuntimeError::SetupRequired { profile, .. } = error else {
        panic!("not a setup refusal: {error:?}");
    };
    profile
}

/// The position in its chain of the member a run was pinned to.
pub(super) fn pinned(model: &RoutedModel, run: &str) -> Option<usize> {
    model
        .route_pins(run)
        .iter()
        .find(|pin| !crate::compose::backend::is_backend_metadata(pin))
        .map(|pin| pin.position)
}

// Given: a new run whose head is not set up, with healthy members behind it
// When: the run is admitted, and when it is admitted with the head chosen by name
// Then: the new run is admitted (its send passes the head by); the named head is refused with the
//       typed refusal naming the profile; the same choice of a member that is set up is admitted
//       although the head is not; nothing is sent anywhere
#[tokio::test]
async fn a_new_run_is_admitted_past_its_unset_head_and_a_named_selection_is_refused() {
    let fixture = fixture(0, false, None);
    let model = &fixture.model;
    model.pin_new_run_backends("new");
    model.admit(&invocation("new"), Role::Worker).await.unwrap();

    model.pin_new_run_backends("named");
    let named = AgentInvocationContext {
        model_preference: preference("profile-0"),
        ..invocation("named")
    };
    let error = model.admit(&named, Role::Worker).await.unwrap_err();
    assert_eq!(refused(&error), "profile-0");

    let behind = AgentInvocationContext {
        model_preference: preference("profile-1"),
        ..invocation("behind")
    };
    model.admit(&behind, Role::Worker).await.unwrap();

    assert!(fixture.sdk.lock().unwrap().is_empty());
    assert_eq!(fixture.plain_sent(), 0);
}

// Given: a role chain [0, 1, 2] in one pool whose quota rule stops the head, and a head that is
//        not set up, one that stands in for a client that could not be built, and (the control)
//        a healthy one
// When: a new run is admitted and makes its first selection
// Then: a head that cannot serve here is admitted at once (no hold on its validation), is never the
//       run's choice, and the run is pinned to the next member with no wait on the head's quota; the
//       move is shown once with the reason; the healthy stopped head is passed by in its pool as
//       ever, with nothing shown; nothing is sent
#[tokio::test]
async fn a_head_that_cannot_serve_here_is_passed_by_in_its_pool_even_when_its_quota_stops_it() {
    for kind in [Kind::NotSetUp, Kind::BuildFailed, Kind::Healthy] {
        let capacity = stop_rule("profile-0");
        let (mut model, requests) = build(
            &[kind, Kind::Healthy, Kind::Healthy],
            vec![None; 3],
            None,
            Some(&capacity),
        );
        let mut rx = watch(&mut model);
        model.pin_new_run_backends("held");
        model
            .admit(&invocation("held"), Role::Worker)
            .await
            .unwrap();
        assert!(model.take_held_admission("held").is_none(), "{kind:?}");

        let selection = model
            .initial_provider_selection(&invocation("held"), Role::Worker, false)
            .await
            .unwrap();

        assert!(selection.is_some(), "{kind:?}");
        assert_eq!(pinned(&model, "held"), Some(1), "{kind:?}");
        assert!(
            model
                .initial_quota_hold(&invocation("held"), Role::Worker)
                .is_none(),
            "{kind:?}"
        );
        let seen = observe(&mut rx);
        match kind {
            Kind::Healthy => {
                assert!(seen.fallbacks.is_empty() && warnings(&seen).is_empty());
            }
            Kind::NotSetUp => assert_passed_by(&seen, 0, 1, &not_set_up(0)),
            Kind::BuildFailed => assert_passed_by(&seen, 0, 1, BUILD_FAILED),
        }
        assert!(requests.iter().all(|sent| sent.lock().unwrap().is_empty()));
    }
}

// Given: a role chain of two pools, [profile-0] then [profile-1, profile-2], whose quota rule
//        stops profile-0; the head not set up, a stand-in client, and (the control) a healthy one
// When: a new run is admitted and makes its first selection
// Then: a head that cannot serve here does not hold the new run in its stopped pool: it is pinned
//       to the next pool's member with no hold and one notice; the healthy stopped head keeps its
//       wait (pinned, held, nothing shown)
#[tokio::test]
async fn a_head_that_cannot_serve_here_does_not_hold_a_new_run_in_its_stopped_pool() {
    for kind in [Kind::NotSetUp, Kind::BuildFailed, Kind::Healthy] {
        let capacity = stop_rule("profile-0");
        let (mut model, _) = build(
            &[kind, Kind::Healthy, Kind::Healthy],
            vec![None; 3],
            Some(&[&[0], &[1, 2]]),
            Some(&capacity),
        );
        let mut rx = watch(&mut model);
        model.pin_new_run_backends("split");
        model
            .admit(&invocation("split"), Role::Worker)
            .await
            .unwrap();

        let selection = model
            .initial_provider_selection(&invocation("split"), Role::Worker, false)
            .await
            .unwrap();

        assert!(selection.is_some(), "{kind:?}");
        let hold = model.initial_quota_hold(&invocation("split"), Role::Worker);
        let seen = observe(&mut rx);
        match kind {
            Kind::Healthy => {
                assert_eq!(pinned(&model, "split"), Some(0));
                assert!(hold.is_some());
                assert!(seen.fallbacks.is_empty() && warnings(&seen).is_empty());
            }
            Kind::NotSetUp | Kind::BuildFailed => {
                assert_eq!(pinned(&model, "split"), Some(1), "{kind:?}");
                assert!(hold.is_none(), "{kind:?}");
                let reason = if kind == Kind::NotSetUp {
                    not_set_up(0)
                } else {
                    BUILD_FAILED.to_owned()
                };
                assert_passed_by(&seen, 0, 1, &reason);
            }
        }
    }
}

// Given: a role chain [profile-0] then [profile-1], where profile-0 is not set up but is neither
//        stopped nor full, and profile-1 is set up but stopped by its quota rule
// When: a new run makes its first selection
// Then: the head is not taken with a slot of its own: the run is pinned to profile-1 with no
//       reservation and waits there for the stop to lift; the move from profile-0 is shown once
//       and nothing is sent
#[tokio::test]
async fn a_free_head_that_cannot_serve_here_is_not_taken_with_a_reservation() {
    let capacity = stop_rule("profile-1");
    let (mut model, requests) = build(
        &[Kind::NotSetUp, Kind::Healthy],
        vec![None; 2],
        Some(&[&[0], &[1]]),
        Some(&capacity),
    );
    let mut rx = watch(&mut model);
    model.pin_new_run_backends("free");
    model
        .admit(&invocation("free"), Role::Worker)
        .await
        .unwrap();

    let selection = model
        .initial_provider_selection(&invocation("free"), Role::Worker, false)
        .await
        .unwrap()
        .expect("the run chose a member");

    assert!(selection.reservation.is_none());
    assert_eq!(pinned(&model, "free"), Some(1));
    assert!(
        model
            .initial_quota_hold(&invocation("free"), Role::Worker)
            .is_some()
    );
    assert_passed_by(&observe(&mut rx), 0, 1, &not_set_up(0));
    assert!(requests.iter().all(|sent| sent.lock().unwrap().is_empty()));
    // The head had a free slot all along: it was only never the choice.
    assert!(model.capacity.try_acquire("profile-0").is_some());
}

// Given: a head that is stopped by its quota rule, a member behind it that is not set up, and a
//        free one after that; and the control where the member behind is set up
// When: a new run makes its first selection
// Then: the member that is not set up is passed by like an unverified one and the run goes to the
//       free one; in the control it takes the member behind
#[tokio::test]
async fn a_member_that_is_not_set_up_is_passed_by_in_the_first_selection() {
    for (ready, expected) in [(false, 2), (true, 1)] {
        let capacity = stop_rule("profile-0");
        let fixture = fixture(1, ready, Some(&capacity));
        let model = &fixture.model;
        model.pin_new_run_backends("scan");
        let selection = model
            .initial_provider_selection(&invocation("scan"), Role::Worker, false)
            .await
            .unwrap();
        assert!(selection.is_some());
        assert_eq!(pinned(model, "scan"), Some(expected), "ready={ready}");
    }
}

// Given: a final-review run whose head is not set up; and one whose head fails its validation
//        so that the loop moves on to a member that is not set up
// When: each is admitted
// Then: both are refused with the typed refusal and none moves on to a healthy member
#[tokio::test]
async fn a_final_review_refuses_the_member_it_would_use() {
    let fixture = fixture(0, false, None);
    fixture.model.pin_new_run_backends("review");
    let error = fixture
        .model
        .admit(&review("review"), Role::Reviewer)
        .await
        .unwrap_err();
    assert_eq!(refused(&error), "profile-0");
    assert_eq!(fixture.plain_sent(), 0);

    let mut fixture = self::fixture(1, false, None);
    let mut results = fixture.model.verification.get().unwrap().clone();
    results.insert(
        "profile-0".into(),
        Err(ProviderError::Request("catalog is down".into())),
    );
    fixture.model.verification = tokio::sync::OnceCell::new_with(Some(results));
    fixture.model.pin_new_run_backends("advanced");
    let error = fixture
        .model
        .admit(&review("advanced"), Role::Reviewer)
        .await
        .unwrap_err();
    assert_eq!(refused(&error), "profile-1");
    assert_eq!(fixture.plain_sent(), 0);
}

// Given: a final-review run whose member is chosen by stage (a stop rule exists)
// When: its head is not set up; and when its head is stopped and the member behind it is not set up
// Then: the head is refused; the member behind is passed by and the free one after it is taken
#[tokio::test]
async fn a_staged_final_review_refuses_its_head_and_passes_others_by() {
    let capacity = stop_rule("profile-2");
    let fixture = fixture(0, false, Some(&capacity));
    fixture.model.pin_new_run_backends("head");
    let error = fixture
        .model
        .admit(&review("head"), Role::Reviewer)
        .await
        .unwrap_err();
    assert_eq!(refused(&error), "profile-0");
    assert_eq!(fixture.plain_sent(), 0);

    let capacity = stop_rule("profile-0");
    let fixture = self::fixture(1, false, Some(&capacity));
    fixture.model.pin_new_run_backends("stage");
    fixture
        .model
        .admit(&review("stage"), Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(pinned(&fixture.model, "stage"), Some(2));
}

// Given: a run admitted while its profile was set up and answered by it, whose profile then stops
//        being set up, and then is set up again; and the same run with the profile chosen by name
// When: it sends
// Then: the role-chain run is switched to the next member by the ordinary model switch (nothing is
//       sent to the member that lost its set-up, the move is shown once) and answered there, and
//       stays there when the member is set up again; the named run ends with the typed refusal and
//       no other member is asked
#[tokio::test]
async fn a_send_after_the_set_up_was_lost_moves_a_role_chain_run_and_refuses_a_named_one() {
    let mut fixture = fixture(0, true, None);
    let mut rx = watch(&mut fixture.model);
    let model = &fixture.model;
    model.pin_new_run_backends("send");
    model
        .admit(&invocation("send"), Role::Worker)
        .await
        .unwrap();
    complete(model, "send").await.unwrap();
    assert_eq!(fixture.sdk.lock().unwrap().len(), 1);
    assert_eq!(pinned(model, "send"), Some(0));

    fixture.ready.store(false, Ordering::SeqCst);
    let switched = complete(model, "send").await;

    assert_eq!(
        switched,
        Err(switch_to(
            1,
            Some("profile=profile-0 model=model-0: provider unavailable")
        ))
    );
    assert_eq!(fixture.sdk.lock().unwrap().len(), 1);
    assert_eq!(fixture.plain_sent(), 0);
    assert_eq!(pinned(model, "send"), Some(1));
    assert_passed_by(&observe(&mut rx), 0, 1, "this profile is not set up");

    complete(model, "send").await.unwrap();
    fixture.ready.store(true, Ordering::SeqCst);
    complete(model, "send").await.unwrap();
    assert_eq!(fixture.sdk.lock().unwrap().len(), 1);
    assert_eq!(fixture.plain[0].lock().unwrap().len(), 2);
    assert_eq!(pinned(model, "send"), Some(1));
    assert!(observe(&mut rx).fallbacks.is_empty());

    // The same loss of set-up, for a run that named the member.
    fixture.ready.store(true, Ordering::SeqCst);
    let named = AgentInvocationContext {
        model_preference: preference("profile-0"),
        ..invocation("named")
    };
    model.pin_new_run_backends("named");
    model.admit(&named, Role::Worker).await.unwrap();
    fixture.ready.store(false, Ordering::SeqCst);
    let error = model
        .complete(&named, Role::Worker, &super::sdk_recovery::work(), &[])
        .await
        .unwrap_err();
    assert_eq!(refused(&error), "profile-0");
    assert_eq!(fixture.sdk.lock().unwrap().len(), 1);
    assert_eq!(fixture.plain[0].lock().unwrap().len(), 2);
    assert!(observe(&mut rx).fallbacks.is_empty());
}

// Given: a run saved with the retired `native` choice on a profile whose SDK is not set up, and a
//        run with no saved choice (it predates the choice)
// When: each is admitted
// Then: both are judged by the SDK, the only backend left, and refused before anything is sent
#[tokio::test]
async fn a_run_saved_without_a_usable_choice_is_judged_by_the_sdk() {
    let fixture = fixture(0, false, None);
    let model = &fixture.model;
    let pin = crate::RoutePinRecord {
        chain: crate::compose::backend::BACKEND_PIN_CHAIN.into(),
        position: 0,
        profile: "profile-0".into(),
        model: "native".into(),
        attributes: Default::default(),
    };
    model.restore_route_pins("retired", &[pin]);
    for run in ["retired", "predates"] {
        let named = AgentInvocationContext {
            model_preference: preference("profile-0"),
            ..invocation(run)
        };
        let error = model.admit(&named, Role::Worker).await.unwrap_err();
        assert_eq!(refused(&error), "profile-0", "{run}");
    }
    assert!(fixture.sdk.lock().unwrap().is_empty());
    assert_eq!(fixture.plain_sent(), 0);
}

// Given: a profile that is not set up, and the same profile once it is
// When: a new run is admitted before and after, on the one verification the model made
// Then: the refusal is judged on each admission and never kept
#[tokio::test]
async fn setting_up_takes_effect_without_a_new_verification() {
    let fixture = fixture(0, false, None);
    let model = &fixture.model;
    model.pin_new_run_backends("first");
    let named = AgentInvocationContext {
        model_preference: preference("profile-0"),
        ..invocation("first")
    };
    assert!(model.admit(&named, Role::Worker).await.is_err());
    fixture.ready.store(true, Ordering::SeqCst);
    model.pin_new_run_backends("second");
    model
        .admit(&invocation("second"), Role::Worker)
        .await
        .unwrap();
    complete(model, "second").await.unwrap();
    assert_eq!(fixture.sdk.lock().unwrap().len(), 1);
}

// Given: a profile that is not set up and a plain provider
// When: the model is asked why a new run cannot start on each
// Then: the profile's own choice for new runs decides: the reason for the first, nothing for the
//       plain one, and nothing for the first once it is set up
#[test]
fn a_new_run_is_judged_by_the_profiles_own_choice() {
    let fixture = fixture(0, false, None);
    assert_eq!(
        fixture.model.new_run_setup_problem("profile-0").as_deref(),
        Some("this profile is not set up")
    );
    assert_eq!(fixture.model.new_run_setup_problem("profile-1"), None);
    fixture.ready.store(true, Ordering::SeqCst);
    assert_eq!(fixture.model.new_run_setup_problem("profile-0"), None);
}

/// A client that counts the catalog lookups made through it and otherwise stands in for `inner`.
struct Counting {
    inner: Arc<dyn ProviderClient>,
    catalog: Arc<std::sync::atomic::AtomicUsize>,
    models: Vec<String>,
}

#[async_trait]
impl ProviderClient for Counting {
    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    fn setup_readiness(&self) -> Result<(), providers::SetupProblem> {
        self.inner.setup_readiness()
    }

    async fn list_models(&self, _: &ProviderAuth) -> Result<Option<Vec<String>>, ProviderError> {
        self.catalog.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.models.clone()))
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.inner.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.inner.stream(auth, request).await
    }
}

/// The route of [`fixture`] with its head not set up and nothing verified yet, behind which sit
/// a Claude subscription profile (`profile-1`) and an API-key provider (`profile-2`); every
/// catalog lookup and every request they would receive is counted.
struct Cold {
    model: RoutedModel,
    catalog: Arc<std::sync::atomic::AtomicUsize>,
    requests: Vec<Requests>,
}

impl Cold {
    fn new(capacity: Option<&ProviderCapacity>) -> Self {
        let Fixture {
            mut model,
            sdk,
            plain,
            ..
        } = fixture(0, false, capacity);
        let catalog = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting = |inner: Arc<dyn ProviderClient>, profile: &str| -> Arc<dyn ProviderClient> {
            Arc::new(Counting {
                inner,
                catalog: Arc::clone(&catalog),
                models: vec![format!("model-{}", &profile["profile-".len()..])],
            })
        };
        let head = model.providers.get_mut("profile-0").unwrap();
        head.client = counting(Arc::clone(&head.client), "profile-0");
        let behind_head: Requests = Arc::clone(&plain[0]);
        let stub = |requests: &Requests| -> Arc<dyn ProviderClient> {
            Arc::new(StubClient {
                result: Ok(response()),
                requests: Arc::clone(requests),
            })
        };
        let second = model.providers.get_mut("profile-1").unwrap();
        second.profile.provider_type = ProviderType::AnthropicSubscription;
        second.profile.new_run_backend = Some(AgentSdk);
        let behind_client = counting(stub(&behind_head), "profile-1");
        second.subscription = Some(SubscriptionClients {
            sdk: Arc::clone(&behind_client),
        });
        second.client = behind_client;
        let third = model.providers.get_mut("profile-2").unwrap();
        third.client = counting(stub(&plain[1]), "profile-2");
        model.verification = tokio::sync::OnceCell::new();
        Self {
            model,
            catalog,
            requests: vec![sdk, behind_head, Arc::clone(&plain[1])],
        }
    }

    /// Nothing was asked of any provider: no catalog lookup and no request.
    fn assert_untouched(&self, route: &str) {
        assert_eq!(self.catalog.load(Ordering::SeqCst), 0, "{route}: catalog");
        for requests in &self.requests {
            assert!(requests.lock().unwrap().is_empty(), "{route}: request");
        }
    }
}

// Given: a head that is not set up and has not been verified, with a Claude subscription
//        profile and an API-key provider behind it
// When: a new run, a named head, a final-review run and a staged final-review run are admitted
// Then: the named head and both final reviews are refused with the typed refusal before any
//       catalog lookup, and neither provider behind the head sees a lookup or a request; the new
//       run is admitted (its send passes the head by) and nothing is sent to any provider
#[tokio::test]
async fn an_unset_head_is_refused_before_a_catalog_lookup_or_a_request_reaches_a_member_behind() {
    let capacity = stop_rule("profile-2");
    for (route, staged) in [
        ("new", false),
        ("named", false),
        ("review", false),
        ("staged", true),
    ] {
        let cold = Cold::new(staged.then_some(&capacity));
        let run = format!("run-{route}");
        cold.model.pin_new_run_backends(&run);
        let invocation = match route {
            "named" => AgentInvocationContext {
                model_preference: preference("profile-0"),
                ..invocation(&run)
            },
            "review" | "staged" => review(&run),
            _ => invocation(&run),
        };
        let role = if invocation.review_basis.is_some() {
            Role::Reviewer
        } else {
            Role::Worker
        };
        if route == "new" {
            cold.model.admit(&invocation, role).await.unwrap();
            for requests in &cold.requests {
                assert!(requests.lock().unwrap().is_empty(), "{route}: request");
            }
            continue;
        }
        let error = cold.model.admit(&invocation, role).await.unwrap_err();
        assert_eq!(refused(&error), "profile-0", "{route}");
        cold.assert_untouched(route);
    }
}

// Given: a run whose saved choice is the SDK, on a profile whose SDK is not set up
// When: the run is admitted again
// Then: the restored run is refused by its saved choice and nothing is sent
#[tokio::test]
async fn a_run_restored_on_the_sdk_is_refused_again_by_its_saved_choice() {
    let fixture = fixture(0, false, None);
    let pin = crate::RoutePinRecord {
        chain: crate::compose::backend::BACKEND_PIN_CHAIN.into(),
        position: 0,
        profile: "profile-0".into(),
        model: AgentSdk.as_str().into(),
        attributes: Default::default(),
    };
    let model = &fixture.model;
    model.restore_route_pins("restored", &[pin]);
    let named = AgentInvocationContext {
        model_preference: preference("profile-0"),
        ..invocation("restored")
    };
    let error = model.admit(&named, Role::Worker).await.unwrap_err();
    assert_eq!(refused(&error), "profile-0");
    assert!(fixture.sdk.lock().unwrap().is_empty());
    assert_eq!(fixture.plain_sent(), 0);
}
