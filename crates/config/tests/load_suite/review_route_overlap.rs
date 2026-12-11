//! A final-review route that is also in the Worker chain is allowed: loading succeeds and
//! only warns, and the configured chains are kept as written.

use config::{Config, LoadOptions};

#[derive(Clone, Default)]
struct LogBuffer(std::sync::Arc<std::sync::Mutex<String>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer lock")
            .push_str(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs<T>(action: impl FnOnce() -> T) -> (T, String) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .without_time()
        .finish();
    let result = tracing::subscriber::with_default(subscriber, action);
    let logs = buffer.0.lock().expect("log buffer lock").clone();
    (result, logs)
}

const PROVIDERS: &str = r#"
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = ["m", "n"]
default_model = "m"

[routing.routes]
sol = [{ profile = "local" }]
opus = [{ profile = "local", model = "n" }]
alias = [{ profile = "local", model = "n" }]
"#;

const OVERLAP_MESSAGE: &str = "final-review route is also in the effective Worker chain";

/// Loads `agents` on top of the shared routes both ways, returning the strict result's
/// config and the logs of both loads.
fn load_both(agents: &str) -> (Config, String) {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!("version = 3\n{PROVIDERS}\n{agents}"),
    )
    .unwrap();
    let options = LoadOptions {
        user_config_dir: Some(user),
        read_env: false,
        ..Default::default()
    };
    let (strict, strict_logs) = capture_logs(|| Config::load_strict(&options));
    let (tolerant, tolerant_logs) = capture_logs(|| Config::load(&options));
    let strict = strict.expect("an overlap does not fail a strict load");
    let tolerant = tolerant.expect("an overlap does not fail a tolerant load");
    assert_eq!(strict.agents, tolerant.agents);
    assert_eq!(
        strict_logs.matches(OVERLAP_MESSAGE).count(),
        tolerant_logs.matches(OVERLAP_MESSAGE).count()
    );
    (strict, strict_logs)
}

// Given: a Worker chain [sol, opus] and a final-review chain [opus]
// When: the file is loaded strictly and tolerantly
// Then: both succeed, one warning names the base review chain and the route, a category that
//       only inherits the base adds none, and the configured chains keep their order and effort
#[test]
fn a_shared_review_route_loads_with_one_base_warning() {
    let (config, logs) = load_both(
        r#"
[agents.worker]
models = [{ route = "sol" }, { route = "opus" }]
review_models = [{ route = "opus", reasoning_effort = "high" }]

[agents.worker.categories.wide]
generation = { max_tokens = 10 }
"#,
    );
    assert_eq!(logs.matches(OVERLAP_MESSAGE).count(), 1, "{logs}");
    assert!(logs.contains("path=agents.worker.review_models"), "{logs}");
    assert!(logs.contains("category=\"base\""), "{logs}");
    assert!(logs.contains("route=opus"), "{logs}");
    assert!(!logs.contains("fails when used"), "{logs}");
    assert_eq!(
        config.agents.worker.review_models,
        [config::ChainEntryConfig::with_effort("opus", "high")]
    );
    let models: Vec<_> = config
        .agents
        .worker
        .models
        .iter()
        .map(|entry| entry.route.as_str())
        .collect();
    assert_eq!(models, ["sol", "opus"]);
}

// Given: an alias route that names the same model as a Worker route
// When: the file is loaded
// Then: nothing is reported, because only identical route names are compared
#[test]
fn an_alias_of_the_same_model_is_not_reported() {
    let (_, logs) = load_both(
        r#"
[agents.worker]
models = [{ route = "opus" }]
review_models = [{ route = "alias" }]
"#,
    );
    assert!(!logs.contains(OVERLAP_MESSAGE), "{logs}");
}

// Given: a base whose chains do not overlap, and a category whose own Worker chain does
//        overlap with the review chain it inherits
// When: the file is loaded
// Then: the warning names that category and the inherited review chain, and no other
#[test]
fn a_category_that_overrides_one_side_is_reported_with_its_own_name() {
    let (_, logs) = load_both(
        r#"
[agents.worker]
models = [{ route = "sol" }]
review_models = [{ route = "opus" }]

[agents.worker.categories.wide]
models = [{ route = "opus" }]
"#,
    );
    assert_eq!(logs.matches(OVERLAP_MESSAGE).count(), 1, "{logs}");
    assert!(logs.contains("category=\"wide\""), "{logs}");
    assert!(logs.contains("path=agents.worker.review_models"), "{logs}");
}

// Given: a named role profile whose own category review chain overlaps its Worker chain
// When: the file is loaded
// Then: the warning carries the profile's path
#[test]
fn a_role_profile_overlap_is_reported_under_the_profile() {
    let (config, logs) = load_both(
        r#"
[role_profiles.named.routing.routes]
sol = [{ profile = "local" }]

[role_profiles.named.agents.worker]
models = [{ route = "sol" }]

[role_profiles.named.agents.worker.categories.quick]
review_models = [{ route = "sol" }]
"#,
    );
    assert_eq!(logs.matches(OVERLAP_MESSAGE).count(), 1, "{logs}");
    assert!(
        logs.contains("path=role_profiles.named.agents.worker.categories.quick.review_models"),
        "{logs}"
    );
    assert!(logs.contains("category=\"quick\""), "{logs}");
    assert_eq!(
        config.role_profiles["named"].agents.worker.categories["quick"].review_models,
        [config::ChainEntryConfig::route("sol")]
    );
}

// Given: a `module-fix` category that sets its own models and effort and nothing else
// When: the file is loaded
// Then: its models and effort are its own, its review chain is the Worker's, a route shared
//       with no review route adds no warning, and a misspelt category is refused
#[test]
fn module_fix_takes_its_own_models_and_the_worker_review_chain() {
    let (config, logs) = load_both(
        r#"
[agents.worker]
models = [{ route = "sol" }]
review_models = [{ route = "opus", reasoning_effort = "high" }]

[agents.worker.categories.module-fix]
models = [{ route = "alias", reasoning_effort = "medium" }]
"#,
    );
    assert!(!logs.contains(OVERLAP_MESSAGE), "{logs}");
    let binding = &config.agents.worker.categories["module-fix"];
    assert_eq!(
        binding.models,
        [config::ChainEntryConfig::with_effort("alias", "medium")]
    );
    assert!(binding.review_models.is_empty());
    let (review, path) = config.agents.worker.review_chain(Some("module-fix"));
    assert_eq!(
        review,
        [config::ChainEntryConfig::with_effort("opus", "high")]
    );
    assert_eq!(path, "worker.review_models");
    assert_eq!(
        config
            .agents
            .binding_for("worker", Some("module-fix"))
            .unwrap()
            .head_route(),
        "alias"
    );

    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "version = 3\n{PROVIDERS}\n[agents.worker.categories.module_fix]\nmodels = [{{ route = \"alias\" }}]\n"
        ),
    )
    .unwrap();
    let error = Config::load_strict(&LoadOptions {
        user_config_dir: Some(user),
        read_env: false,
        ..Default::default()
    })
    .expect_err("a misspelt category is refused")
    .to_string();
    assert!(error.contains("module_fix"), "{error}");
    assert!(error.contains("module-fix"), "{error}");
}
