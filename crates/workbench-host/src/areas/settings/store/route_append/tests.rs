use super::*;
use crate::areas::settings::store::Saved;
use std::{path::Path, sync::Arc};
use workbench_protocol::namespaces::settings::{
    CredentialRef, ModelInput, OpenaiCompatibleKind, ProviderInput,
};

/// The pool the `planner` uses, served by `base`.
const BASE: &str = "version = 3\n\
[providers.base]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['k3']\n\
default_model = 'k3'\n\
\n\
[agents.roles.planner]\n\
models = [{ route = 'pool' }]\n\
\n\
[routing.routes]\n\
pool = [{ profile = 'base', model = 'k3' }]\n\
unused = [{ profile = 'base', model = 'k3' }]\n";

const POOL_LINE: &str = "pool = [{ profile = 'base', model = 'k3' }]";
const ADDED: &str = r#"{ profile = "added", model = "k3", auto = true }"#;

struct World {
    dir: tempfile::TempDir,
    store: ConfigStore,
    catalog: ModelCatalog,
}

impl World {
    /// `k3` and `k3-b` are one model of the catalog, `other` another one.
    async fn new(config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let model = |id: &str, canonical: &str| serde_json::json!({"id": id, "canonical_model_id": canonical});
        let cache = dir.path().join("catalog");
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(
            cache.join("models-dev.json"),
            serde_json::json!({"fetched_at": 1_800_000_000_u64, "api": {"vendor": {"models": {
                "k3": model("k3", "maker/k3"),
                "k3-b": model("k3-b", "maker/k3"),
                "other": model("other", "maker/other"),
            }}}})
            .to_string(),
        )
        .unwrap();
        let catalog = ModelCatalog::load_cached(&cache).await.unwrap();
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

    fn route(&self, scope: &str, name: &str) -> Vec<RouteCandidateConfig> {
        let config = Config::load_unresolved(&self.store.options()).unwrap();
        route_of(&config, scope, name).cloned().unwrap_or_default()
    }

    fn save(&self, name: &str, models: &[&str]) -> Saved {
        self.save_as(None, name, models)
    }

    fn save_as(&self, original: Option<&str>, name: &str, models: &[&str]) -> Saved {
        self.store
            .save_provider(
                &self.store.revision().unwrap(),
                original,
                &provider(name, models),
                Some(&self.catalog),
            )
            .unwrap()
    }

    fn before_replace(&self, hook: impl FnOnce() + Send + 'static) {
        *self.store.before_replace.lock().unwrap() = Some(Box::new(hook));
    }
}

fn provider(name: &str, models: &[&str]) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: name.into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: "https://llm.example.invalid/v1".into(),
        credential: CredentialRef::Env {
            var: "EVORCH_TEST_ABSENT_KEY".into(),
        },
        models: models
            .iter()
            .map(|id| ModelInput {
                id: (*id).into(),
                enabled: true,
                kind: None,
                context_override: None,
            })
            .collect(),
        excluded_models: vec![],
        default_model: models[0].into(),
        supports_fast: false,
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
    }
}

fn added(profile: &str, model: &str) -> RouteCandidateConfig {
    RouteCandidateConfig {
        profile: profile.into(),
        model: Some(model.into()),
        auto: true,
        ..Default::default()
    }
}

fn report(saved: Saved) -> (RouteAppendSummary, RouteAppendReport) {
    let (summary, report) = saved
        .route_append
        .expect("a model was newly enabled")
        .into_report(OperationId::new("op").unwrap());
    report.validate().unwrap();
    (summary, report)
}

/// (route, reason) of the skipped rows.
fn skipped(report: &RouteAppendReport) -> Vec<(Option<&str>, RouteEditSkipReason)> {
    report
        .skipped
        .iter()
        .map(|row| (row.route.as_deref(), row.reason))
        .collect()
}

#[tokio::test]
async fn a_new_providers_model_is_added_last_to_the_routes_a_role_uses() {
    let config = format!(
        "{BASE}\n\
        [role_profiles.cheap.agents.roles.planner]\n\
        models = [{{ route = 'pool' }}]\n\
        [role_profiles.cheap.routing.routes]\n\
        pool = [{{ profile = 'base', model = 'k3' }}]\n"
    );
    let world = World::new(&config).await;

    let (summary, report) = report(world.save("added", &["k3"]));

    for scope in ["default", "cheap"] {
        assert_eq!(
            world.route(scope, "pool").last(),
            Some(&added("added", "k3"))
        );
        assert_eq!(world.route(scope, "pool").len(), 2);
    }
    assert_eq!(world.route("default", "unused").len(), 1);
    assert_eq!((summary.added, summary.skipped), (2, 0));
    assert_eq!(report.catalog_fetched_at, Some(1_800_000_000));
    assert_eq!(
        report
            .added
            .iter()
            .map(|row| (
                row.scope.clone(),
                row.route.as_deref(),
                row.model.as_deref()
            ))
            .collect::<Vec<_>>(),
        [
            (ReportScope::Default, Some("pool"), Some("k3")),
            (ReportScope::Named("cheap".into()), Some("pool"), Some("k3")),
        ]
    );
    // What was written before is there as it was, in its order.
    assert!(world.config().contains(&format!(
        "pool = [{{ profile = 'base', model = 'k3' }}, {ADDED}]"
    )));
}

#[tokio::test]
async fn a_newly_enabled_model_of_a_saved_provider_is_added_and_a_removed_one_stays_removed() {
    let world = World::new(BASE).await;
    assert_eq!(
        report(world.save("added", &["other"])).0,
        RouteAppendSummary::default()
    );

    let (summary, _) = report(world.save_as(Some("added"), "added", &["other", "k3-b"]));
    assert_eq!(summary.added, 1);
    assert_eq!(
        world.route("default", "pool").last(),
        Some(&added("added", "k3-b"))
    );

    let text = world.config();
    let removed = text.replace(
        r#", { profile = "added", model = "k3-b", auto = true }"#,
        "",
    );
    assert_ne!(removed, text);
    world.write("config.toml", &removed);
    let saved = world.save_as(Some("added"), "added", &["other", "k3-b"]);

    assert!(saved.route_append.is_none(), "nothing is newly enabled");
    assert_eq!(world.route("default", "pool").len(), 1);
}

#[tokio::test]
async fn an_earlier_model_matching_the_same_route_as_the_new_one_makes_it_a_conflict() {
    let world = World::new(BASE).await;
    // Enabled earlier and in no route: the user removed it.
    world.write(
        "config.toml",
        &format!(
            "{BASE}\n[providers.added]\ntype = 'openai-compatible'\n\
            base_url = 'https://llm.example.invalid/v1'\napi_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
            models = ['k3']\ndefault_model = 'k3'\n"
        ),
    );

    let (summary, report) = report(world.save_as(Some("added"), "added", &["k3", "k3-b"]));

    assert_eq!((summary.added, summary.skipped), (0, 1));
    assert_eq!(
        skipped(&report),
        [(Some("pool"), RouteEditSkipReason::SeveralModelsMatch)]
    );
    assert_eq!(report.skipped[0].models, ["k3", "k3-b"]);
    assert_eq!(world.route("default", "pool").len(), 1);

    // A conflict among earlier models only is not reported again.
    let (summary, _) =
        self::report(world.save_as(Some("added"), "added", &["k3", "k3-b", "other"]));
    assert_eq!(summary, RouteAppendSummary::default());
}

#[tokio::test]
async fn without_the_catalog_the_provider_is_saved_and_no_route_is_looked_at() {
    let world = World::new(BASE).await;

    let saved = world
        .store
        .save_provider(
            &world.store.revision().unwrap(),
            None,
            &provider("added", &["k3"]),
            None,
        )
        .unwrap();
    let (summary, report) = report(saved);

    assert!(summary.catalog_unavailable);
    assert_eq!((summary.added, summary.skipped), (0, 0));
    assert_eq!(report.catalog_fetched_at, None);
    assert!(world.config().contains("added"));
    assert_eq!(world.route("default", "pool").len(), 1);
}

#[tokio::test]
async fn what_an_included_file_owns_is_not_extended_and_the_file_is_not_written() {
    const INCLUDED: &str = "[agents.roles.advisor]\n\
        models = [{ route = 'shared' }]\n\
        [routing.routes]\n\
        shared = [{ profile = 'base', model = 'k3' }]\n\
        [role_profiles.team.agents.roles.planner]\n\
        models = [{ route = 'pool' }]\n\
        [role_profiles.team.routing.routes]\n\
        pool = [{ profile = 'base', model = 'k3' }]\n";
    let world = World::new(&format!("include = ['team.toml']\n{BASE}")).await;
    world.write("team.toml", INCLUDED);

    let (summary, report) = report(world.save("added", &["k3"]));

    assert_eq!((summary.added, summary.skipped), (1, 2));
    assert_eq!(world.route("default", "pool").len(), 2);
    assert_eq!(world.route("default", "shared").len(), 1);
    assert_eq!(world.route("team", "pool").len(), 1);
    assert_eq!(world.file("team.toml"), INCLUDED);
    let file = world.dir.path().join("team.toml").display().to_string();
    for row in &report.skipped {
        assert_eq!(row.reason, RouteEditSkipReason::IncludedFile);
        assert_eq!(row.file.as_deref(), Some(file.as_str()));
        // Names only the included file has are not shown.
        assert_eq!(row.route, None);
    }
    assert_eq!(report.skipped[0].scope, ReportScope::Default);
    assert_eq!(report.skipped[1].scope, ReportScope::Withheld);
}

#[tokio::test]
async fn a_route_the_file_alone_holds_differently_is_a_name_conflict() {
    let world = World::new(BASE).await;
    let effective = world.store.compose(BASE).unwrap();
    let mut local = effective.clone();
    push_candidate(&mut local, "default", "pool", &added("base", "k3-b"));
    let item = Item {
        scope: "default".into(),
        route: "pool".into(),
        found: Match::Add(added("added", "k3")),
    };
    let try_with = |local: &Config| {
        world.store.try_append(
            BASE,
            &effective,
            Some(local),
            &item,
            &added("added", "k3"),
            Limits::default(),
        )
    };

    assert_eq!(
        try_with(&local).map(|_| ()),
        Err(RouteEditSkipReason::NameConflict)
    );
}

#[tokio::test]
async fn a_route_that_does_not_take_a_local_insertion_is_left_and_the_others_are_added() {
    let config = BASE
        .replace(
            "models = [{ route = 'pool' }]",
            "models = [{ route = 'first' }, { route = 'pool' }, { route = 'zed' }]",
        )
        .replace(
            POOL_LINE,
            "first = [{ profile = 'base', model = 'k3' }]\n\
            pool = [\n  { profile = 'base', model = 'k3' } # primary\n]\n\
            zed = [{ profile = 'base', model = 'k3' }]",
        );
    let world = World::new(&config).await;

    let (summary, report) = report(world.save("added", &["k3"]));

    assert_eq!((summary.added, summary.skipped), (2, 1));
    assert_eq!(
        skipped(&report),
        [(Some("pool"), RouteEditSkipReason::UneditableForm)]
    );
    assert_eq!(world.route("default", "first").len(), 2);
    assert_eq!(world.route("default", "pool").len(), 1);
    assert_eq!(world.route("default", "zed").len(), 2);
    assert!(
        world
            .config()
            .contains("  { profile = 'base', model = 'k3' } # primary\n]")
    );
    assert!(world.config().contains("[providers.added]"));
}

#[tokio::test]
async fn a_last_check_that_does_not_match_takes_no_addition() {
    let world = World::new(BASE).await;
    let effective = world.store.compose(BASE).unwrap();
    let text =
        config::append_route_candidate(BASE, "default", "pool", &added("base", "k3-b")).unwrap();
    let scopes = BTreeSet::from(["default".to_owned()]);
    let holds = |expected: &Config| {
        world
            .store
            .additions_hold(&text, expected, &scopes, Limits::default())
    };
    let mut expected = effective.clone();
    push_candidate(&mut expected, "default", "pool", &added("base", "k3-b"));

    assert!(holds(&expected));
    assert!(!holds(&effective));
}

#[tokio::test]
async fn a_route_and_a_file_at_their_bounds_are_left() {
    let full = vec!["{ profile = 'base', model = 'k3' }"; MAX_ROUTE_CANDIDATES].join(", ");
    let config = BASE.replace(POOL_LINE, &format!("pool = [{full}]"));
    let world = World::new(&config).await;
    let (_, report) = report(world.save("added", &["k3"]));
    assert_eq!(
        skipped(&report),
        [(Some("pool"), RouteEditSkipReason::CandidateLimit)]
    );

    // Two routes, and room for one more candidate only.
    let config = BASE
        .replace(
            "models = [{ route = 'pool' }]",
            "models = [{ route = 'pool' }, { route = 'second' }]",
        )
        .replace(
            POOL_LINE,
            &format!("{POOL_LINE}\nsecond = [{{ profile = 'base', model = 'k3' }}]"),
        );
    let world = World::new(&config).await;
    let before = world.store.compose(&config).unwrap();
    let text = format!(
        "{config}\n[providers.added]\ntype = 'openai-compatible'\n\
        base_url = 'https://llm.example.invalid/v1'\napi_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
        models = ['k3']\ndefault_model = 'k3'\n"
    );
    let plan = |limits| {
        let planned = world
            .store
            .plan_route_append(&before, None, "added", Some(&world.catalog), &text, limits)
            .unwrap();
        planned.plan.into_report(OperationId::new("op").unwrap()).1
    };
    let one_more = plan(Limits {
        document_bytes: text.len() + ADDED.len() + 2,
        ..Limits::default()
    });
    assert_eq!(one_more.added.len(), 1);
    assert_eq!(
        skipped(&one_more),
        [(Some("second"), RouteEditSkipReason::SizeLimit)]
    );

    let no_view = plan(Limits {
        view_bytes: 10,
        ..Limits::default()
    });
    assert_eq!(
        skipped(&no_view),
        [
            (Some("pool"), RouteEditSkipReason::SizeLimit),
            (Some("second"), RouteEditSkipReason::SizeLimit),
        ]
    );
}

#[tokio::test]
async fn an_included_routing_file_that_changes_during_the_save_keeps_the_additions_out() {
    let world = World::new(&format!("include = ['routes.d/*.toml']\n{BASE}")).await;
    const LATE: &str = "[routing.routes]\nlate = [{ profile = 'base', model = 'k3' }]\n";
    let dir = world.dir.path().to_path_buf();
    world.before_replace(move || {
        std::fs::create_dir_all(dir.join("routes.d")).unwrap();
        std::fs::write(dir.join("routes.d/late.toml"), LATE).unwrap();
    });

    let (summary, report) = report(world.save("added", &["k3"]));

    assert_eq!((summary.added, summary.skipped), (0, 1));
    assert_eq!(
        skipped(&report),
        [(Some("pool"), RouteEditSkipReason::ConfigChanged)]
    );
    assert!(world.config().contains("[providers.added]"));
    assert_eq!(world.route("default", "pool").len(), 1);
    assert_eq!(world.file("routes.d/late.toml"), LATE);
}

#[tokio::test]
async fn an_agents_file_that_drops_the_last_use_of_a_route_keeps_the_additions_out() {
    let config = BASE.replace(
        "[agents.roles.planner]\nmodels = [{ route = 'pool' }]\n",
        "",
    );
    let world = World::new(&format!("include = ['agents.toml']\n{config}")).await;
    world.write(
        "agents.toml",
        "[agents.roles.planner]\nmodels = [{ route = 'pool' }]\n",
    );
    const UNUSED: &str = "[agents.roles.planner]\nmodels = []\n";
    let dir: std::path::PathBuf = world.dir.path().to_path_buf();
    world.before_replace(move || {
        std::fs::write(Path::new(&dir).join("agents.toml"), UNUSED).unwrap()
    });

    let (summary, report) = report(world.save("added", &["k3"]));

    assert_eq!((summary.added, summary.skipped), (0, 1));
    assert_eq!(
        skipped(&report),
        [(Some("pool"), RouteEditSkipReason::ConfigChanged)]
    );
    assert!(world.config().contains("[providers.added]"));
    assert_eq!(world.route("default", "pool").len(), 1);
    assert_eq!(world.file("agents.toml"), UNUSED);
}

#[tokio::test]
async fn a_name_that_looks_like_a_credential_is_counted_but_not_shown() {
    let secret = format!("sk-{}", "a1b2".repeat(8));
    let config = BASE
        .replace("route = 'pool'", &format!("route = '{secret}'"))
        .replace(
            POOL_LINE,
            &format!("{secret} = [{{ profile = 'base', model = 'k3' }}]"),
        );
    let world = World::new(&config).await;

    let (summary, report) = report(world.save("added", &["k3"]));

    assert_eq!(summary.added, 1);
    assert_eq!(report.added[0].route, None);
    assert!(!serde_json::to_string(&report).unwrap().contains(&secret));
}

fn row(route: &str, reason: Option<RouteEditSkipReason>) -> Row {
    Row {
        scope: ReportScope::Default,
        route: Some(route.into()),
        provider: Some("work".into()),
        models: vec!["model".into()],
        models_withheld: 0,
        reason,
        file: None,
    }
}

/// The bounds of a report, its counts, and a row for every reason that occurred.
fn check_packed(rows: &[Row]) -> RouteAppendReport {
    let report = pack_report(OperationId::new("op").unwrap(), Some(u64::MAX), rows);
    report.validate().unwrap();
    assert!(serde_json::to_vec(&report).unwrap().len() <= MAX_ROUTE_APPEND_REPORT_BYTES);
    let added = rows.iter().filter(|row| row.reason.is_none()).count();
    assert_eq!(report.added.len() + report.omitted_added as usize, added);
    assert_eq!(
        report.skipped.len() + report.omitted_skipped as usize,
        rows.len() - added
    );
    let occurred: BTreeSet<_> = rows.iter().filter_map(|row| row.reason).collect();
    let shown: BTreeSet<_> = report.skipped.iter().map(|row| row.reason).collect();
    assert_eq!(shown, occurred);
    report
}

#[test]
fn a_reason_past_the_row_limit_keeps_a_row() {
    let mut rows: Vec<Row> = (0..MAX_ROUTE_APPEND_ROWS)
        .map(|n| row(&format!("r{n}"), Some(RouteEditSkipReason::IncludedFile)))
        .collect();
    rows.push(row("last", Some(RouteEditSkipReason::SeveralModelsMatch)));

    let report = check_packed(&rows);

    assert_eq!(report.skipped.len(), MAX_ROUTE_APPEND_ROWS);
    assert_eq!(report.omitted_skipped, 1);
    // In the order of the routes, not of the packing.
    assert_eq!(report.skipped[0].route.as_deref(), Some("r0"));
    assert_eq!(
        report.skipped.last().unwrap().route.as_deref(),
        Some("last")
    );
}

#[test]
fn the_longest_names_of_every_reason_fit_the_report() {
    // Quotes and backslashes are what JSON writes longer.
    let long = |max: usize| "\"\\".repeat(max / 2);
    let reasons = [
        RouteEditSkipReason::IncludedFile,
        RouteEditSkipReason::NameConflict,
        RouteEditSkipReason::UneditableForm,
        RouteEditSkipReason::SeveralModelsMatch,
        RouteEditSkipReason::CandidateLimit,
        RouteEditSkipReason::SizeLimit,
        RouteEditSkipReason::ConfigChanged,
    ];
    let rows: Vec<Row> = (0..200)
        .map(|n| Row {
            scope: ReportScope::Named(long(MAX_NAME_BYTES)),
            route: Some(long(MAX_NAME_BYTES)),
            provider: Some(long(MAX_NAME_BYTES)),
            models: vec![long(MAX_NAME_BYTES); MAX_ROUTE_APPEND_MODELS],
            models_withheld: 3,
            reason: (n % 8 != 7).then(|| reasons[n % 8]),
            file: Some(long(MAX_FILE_BYTES)),
        })
        .collect();

    let report = check_packed(&rows);

    assert!(report.omitted_added > 0 && report.omitted_skipped > 0);
}
