use super::*;
use workbench_protocol::{ids::OperationId, namespaces::settings::AddGeneratedRoutes};

/// Two providers that serve the same models.
const BASE: &str = "version = 3\n\
# kept as written\n\
[providers.one]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['k3', 'other']\n\
default_model = 'k3'\n\
[providers.two]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['k3', 'other']\n\
default_model = 'k3' # last line";

struct World {
    dir: tempfile::TempDir,
    store: ConfigStore,
    catalog: Arc<ModelCatalog>,
}

impl World {
    async fn new(config: &str) -> Self {
        Self::with_catalog(config, &[("k3", "maker/k3"), ("other", "maker/other")]).await
    }

    /// `models`: (model ID, canonical ID) of the catalog.
    async fn with_catalog(config: &str, models: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let models: serde_json::Map<_, _> = models
            .iter()
            .map(|(id, canonical)| {
                (
                    (*id).to_owned(),
                    serde_json::json!({"id": id, "canonical_model_id": canonical}),
                )
            })
            .collect();
        let cache = dir.path().join("catalog");
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(
            cache.join("models-dev.json"),
            serde_json::json!({"fetched_at": 1_800_000_000_u64,
                "api": {"vendor": {"models": models}}})
            .to_string(),
        )
        .unwrap();
        let catalog = Arc::new(ModelCatalog::load_cached(&cache).await.unwrap());
        let store = ConfigStore::new(dir.path().to_path_buf(), Arc::new(Config::default()));
        Self {
            dir,
            store,
            catalog,
        }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    fn config(&self) -> String {
        self.file("config.toml")
    }

    fn prepare(&self, profile: Option<&str>) -> Result<PreparedRoutes, SaveError> {
        self.store.prepare_generated_routes(
            PrepareGeneratedRoutes {
                operation_id: OperationId::new("prepare").unwrap(),
                expected_revision: self.store.revision().unwrap(),
                profile: profile.map(str::to_owned),
            },
            self.catalog.clone(),
        )
    }

    fn add(
        &self,
        prepared: &PreparedRoutes,
        names: &[&str],
    ) -> Result<SettingsRevision, SaveError> {
        self.store
            .add_generated_routes(prepared, &add(prepared, names), None)
    }
}

fn add(prepared: &PreparedRoutes, names: &[&str]) -> AddGeneratedRoutes {
    AddGeneratedRoutes {
        operation_id: OperationId::new("add").unwrap(),
        prepare_id: prepared.view.prepare_id.clone(),
        expected_revision: prepared.view.revision.clone(),
        names: names.iter().map(|name| (*name).to_owned()).collect(),
    }
}

fn names(prepared: &PreparedRoutes) -> Vec<&str> {
    prepared
        .view
        .proposals
        .iter()
        .map(|route| route.name.as_str())
        .collect()
}

fn refusal<T>(result: Result<T, SaveError>) -> String {
    match result {
        Err(SaveError::Invalid(message)) => message,
        Err(other) => panic!("another refusal: {other:?}"),
        Ok(_) => panic!("not refused"),
    }
}

fn members(candidates: &[RouteCandidateConfig]) -> Vec<(&str, &str, bool)> {
    candidates
        .iter()
        .map(|c| (c.profile.as_str(), c.model.as_deref().unwrap(), c.auto))
        .collect()
}

#[tokio::test]
async fn only_the_selected_routes_are_added_after_the_file_as_it_is() {
    let world = World::new(BASE).await;
    let prepared = world.prepare(None).unwrap();
    assert_eq!(
        names(&prepared),
        ["maker/k3:standard", "maker/other:standard"]
    );
    assert_eq!(prepared.view.profile, None);
    assert_eq!(world.config(), BASE, "a preview writes nothing");

    let revision = world.add(&prepared, &["maker/k3:standard"]).unwrap();

    let after = world.config();
    assert!(after.starts_with(BASE), "{after}");
    assert_eq!(revision, world.store.revision().unwrap());
    let config = Config::load_unresolved(&world.store.options()).unwrap();
    assert_eq!(config.routing.routes.len(), 1);
    assert_eq!(
        members(&config.routing.routes["maker/k3:standard"]),
        [("one", "k3", false), ("two", "k3", false)]
    );
    // The preview quoted the file from before the add.
    assert!(matches!(
        world.add(&prepared, &["maker/other:standard"]),
        Err(SaveError::Stale)
    ));
    assert_eq!(world.config(), after);
    let next = world.prepare(Some("default")).unwrap();
    assert_eq!(names(&next), ["maker/other:standard"]);
    assert_eq!(next.view.not_proposed.already_grouped, 1);
}

#[tokio::test]
async fn a_name_that_was_not_shown_or_is_given_twice_adds_nothing() {
    let world = World::new(BASE).await;
    let prepared = world.prepare(None).unwrap();

    for selection in [
        &["maker/k3:fast"][..],
        &["maker/k3:standard", "maker/k3:standard"][..],
        &["maker/k3:standard", "elsewhere"][..],
    ] {
        refusal(world.add(&prepared, selection));
    }
    let mut stale = add(&prepared, &["maker/k3:standard"]);
    stale.expected_revision = SettingsRevision::from_bytes(&[1; 32]);
    assert!(matches!(
        world.store.add_generated_routes(&prepared, &stale, None),
        Err(SaveError::Stale)
    ));
    assert_eq!(world.config(), BASE);
}

#[tokio::test]
async fn an_included_routing_file_that_changes_stops_the_add() {
    let config = format!("include = ['routes.d/*.toml']\n{BASE}");
    let extra = "[[routing.routes.extra]]\nprofile = 'one'\n";
    for before_the_rename in [true, false] {
        let world = World::new(&config).await;
        let prepared = world.prepare(None).unwrap();
        if before_the_rename {
            std::fs::create_dir(world.dir.path().join("routes.d")).unwrap();
            let file = world.dir.path().join("routes.d/extra.toml");
            *world.store.before_replace.lock().unwrap() = Some(Box::new(move || {
                std::fs::write(file, extra).unwrap();
            }));
        } else {
            world.write("routes.d/extra.toml", extra);
        }

        let said = refusal(world.add(&prepared, &["maker/k3:standard"]));

        assert_eq!(said, CHANGED, "before the rename: {before_the_rename}");
        assert_eq!(world.config(), config);
        assert_eq!(world.file("routes.d/extra.toml"), extra);
    }
}

#[tokio::test]
async fn a_named_profile_takes_routes_in_the_file_and_not_over_an_include() {
    let local = format!(
        "{BASE}\n[[role_profiles.cheap.routing.routes.kept]]\nprofile = 'one'\nmodel = 'other'\n"
    );
    let world = World::new(&local).await;
    let prepared = world.prepare(Some("cheap")).unwrap();
    assert_eq!(prepared.view.profile.as_deref(), Some("cheap"));

    world.add(&prepared, &["maker/k3:standard"]).unwrap();

    let config = Config::load_unresolved(&world.store.options()).unwrap();
    assert!(config.routing.routes.is_empty());
    let cheap = &config.role_profiles["cheap"].routing.routes;
    assert_eq!(
        cheap.keys().collect::<Vec<_>>(),
        ["kept", "maker/k3:standard"]
    );
    refusal(world.prepare(Some("absent")));

    let world = World::new(&format!("include = ['team.toml']\n{BASE}")).await;
    world.write(
        "team.toml",
        "[[role_profiles.team.routing.routes.kept]]\nprofile = 'one'\n",
    );
    let said = refusal(world.prepare(Some("team")));
    assert!(said.contains("team.toml"), "{said}");
}

#[tokio::test]
async fn inline_routing_is_not_rewritten() {
    let config = format!("routing = {{ routes = {{}} }}\n{BASE}");
    let world = World::new(&config).await;
    let prepared = world.prepare(None).unwrap();

    let said = refusal(world.add(&prepared, &["maker/k3:standard"]));

    assert_eq!(said, UNEDITABLE);
    assert_eq!(world.config(), config);
}

#[tokio::test]
async fn a_selection_beyond_the_routes_or_bytes_of_the_screen_adds_nothing() {
    // The existing routes pool `m0`, the default model, so ten identities are left to propose.
    let ids: Vec<String> = (0..11).map(|n| format!("m{n}")).collect();
    let canonical: Vec<String> = ids.iter().map(|id| format!("maker/{id}")).collect();
    let catalog: Vec<(&str, &str)> = ids
        .iter()
        .zip(&canonical)
        .map(|(id, canonical)| (id.as_str(), canonical.as_str()))
        .collect();
    let existing: String = (0..MAX_ROUTES - 6)
        .map(|n| format!("r{n} = [{{ profile = 'one' }}]\n"))
        .collect();
    let config = format!(
        "{}\n[routing.routes]\n{existing}",
        BASE.replace("['k3', 'other']", &format!("['{}']", ids.join("', '")))
            .replace("default_model = 'k3'", "default_model = 'm0'")
    );
    let world = World::with_catalog(&config, &catalog).await;
    let prepared = world.prepare(None).unwrap();
    let all = names(&prepared);
    assert_eq!(all.len(), 10);

    assert_eq!(refusal(world.add(&prepared, &all[..7])), TOO_LARGE);
    for limits in [
        Limits {
            document_bytes: config.len() + 20,
            ..Limits::default()
        },
        Limits {
            view_bytes: 20,
            ..Limits::default()
        },
    ] {
        let refused = world.store.add_generated_routes_within(
            &prepared,
            &add(&prepared, &all[..1]),
            None,
            limits,
        );
        assert_eq!(refusal(refused), TOO_LARGE);
    }
    assert_eq!(world.config(), config);

    world.add(&prepared, &all[..6]).unwrap();
    let routes = route_count(&world.config(), DEFAULT_ROLE_PROFILE).unwrap();
    assert_eq!(routes, MAX_ROUTES);
}

#[tokio::test]
async fn a_name_that_needs_quoting_is_read_back_and_a_secret_one_is_not_shown() {
    let secret = format!("sk-{}", "a1b2".repeat(8));
    let quoted = "maker/a \"b\" \\ c";
    let world = World::with_catalog(BASE, &[("k3", quoted), ("other", secret.as_str())]).await;

    let prepared = world.prepare(None).unwrap();

    let name = format!("{quoted}:standard");
    assert_eq!(names(&prepared), [name.as_str()]);
    assert_eq!(prepared.view.not_proposed.undisplayable, 1);
    let shown = serde_json::to_string(&prepared.view).unwrap();
    assert!(!shown.contains(&secret));
    world.add(&prepared, &[&name]).unwrap();
    let config = Config::load_unresolved(&world.store.options()).unwrap();
    assert_eq!(config.routing.routes.keys().collect::<Vec<_>>(), [&name]);
}

#[test]
fn a_preview_shows_whole_proposals_within_its_bounds_and_counts_the_rest() {
    let candidate = RouteCandidate {
        provider_profile: "p".repeat(MAX_NAME_BYTES),
        model: Some("\"".repeat(MAX_NAME_BYTES)),
        auto: false,
        speed: Default::default(),
        daybreak: Default::default(),
    };
    let route = |n: usize, candidates: usize| GeneratedRoute {
        name: format!("{n:04}"),
        candidates: vec![candidate.clone(); candidates],
    };
    let seed = |counted| GeneratedRoutePreview {
        prepare_id: OperationId::new("o".repeat(128)).unwrap(),
        revision: SettingsRevision::from_bytes(&[0xff; 32]),
        profile: Some("p".repeat(MAX_NAME_BYTES)),
        catalog_fetched_at: Some(u64::MAX),
        proposals: Vec::new(),
        not_proposed: GeneratedRouteCounts {
            over_limit: counted,
            ..Default::default()
        },
    };

    let heavy = pack_preview(seed(1), (0..10).map(|n| route(n, 32)).collect());
    let many = pack_preview(seed(0), (0..MAX_ROUTES + 3).map(|n| route(n, 0)).collect());

    assert!(serde_json::to_vec(&heavy).unwrap().len() <= MAX_GENERATED_ROUTE_PREVIEW_BYTES);
    assert!(!heavy.proposals.is_empty() && heavy.proposals.len() < 10);
    assert!(heavy.proposals.iter().all(|r| r.candidates.len() == 32));
    assert_eq!(
        heavy.not_proposed.over_limit as usize,
        1 + 10 - heavy.proposals.len()
    );
    assert_eq!(many.proposals.len(), MAX_ROUTES);
    assert_eq!(many.not_proposed.over_limit, 3);
}

#[tokio::test]
async fn a_group_over_the_candidates_of_a_route_is_counted_and_not_offered() {
    let providers: String = (0..=MAX_ROUTE_CANDIDATES)
        .map(|n| {
            format!(
                "[providers.p{n}]\ntype = 'openai-compatible'\n\
                 base_url = 'https://llm.example.invalid/v1'\n\
                 api_key_env = 'EVORCH_TEST_ABSENT_KEY'\nmodels = ['k3']\ndefault_model = 'k3'\n"
            )
        })
        .collect();
    let world = World::new(&format!("version = 3\n{providers}")).await;

    let prepared = world.prepare(None).unwrap();

    assert!(prepared.view.proposals.is_empty());
    assert_eq!(prepared.view.not_proposed.over_limit, 1);
}
