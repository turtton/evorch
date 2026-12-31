//! Routing and Agent roles edits of the `settings` area through the production command
//! path. The first group pins what the whole-document save (`save_document`) does with the
//! texts the settings forms used to produce; the typed commands must give the same results.
use crate::common;

use std::sync::Arc;
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        settings::{SettingsArea, SettingsParts},
    },
    commands::CommandService,
};
use workbench_protocol::{
    commands::Command,
    errors::ErrorCode,
    ids::{OperationId, SessionId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

pub const TWO_ROUTES: &str = r#"version = 3
# the person's note
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = ["m", "n"]
default_model = "m"

[routing.routes]
fast = [{ profile = "local" }]
slow = [{ profile = "local", model = "n" }]
spare = [{ profile = "local" }]
planner = [{ profile = "local" }]

[routing.cooldown]
quota_secs = 7

[agents.explorer]
models = [{ route = "fast" }]

[agents.worker]
models = [{ route = "slow", reasoning_effort = "high" }]
generation = { temperature = 0.2 }

[agents.worker.categories.wide]
models = [{ route = "fast" }]
preset = "careful"
generation = { max_tokens = 4000 }
"#;

const INCLUDE_ALL: &str = "include = [\"config.d/*.toml\"]\n";

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    settings: SettingsArea,
}

impl Fixture {
    fn new(initial: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), initial).unwrap();
        let reload_models: workbench_host::areas::ReloadModels = Arc::new(|| Ok(()));
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let source = host.projection().source("settings").unwrap();
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models,
            tasks: AreaTasks::new(tokio::runtime::Handle::current()),
            source,
            features: Arc::new(workbench_host::areas::settings::feature_options::Unwired),
            model_fetch: workbench_host::areas::settings::provider_models::ModelFetch::unsupported(
            ),
        });
        let host = host.with_areas(Areas {
            settings: settings.clone(),
            ..Default::default()
        });
        Self {
            dir,
            host,
            settings,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn drop_in(&self, name: &str, text: &str) {
        let dir = self.dir.path().join("config.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }

    fn snapshot(&self) -> SettingsSnapshot {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => *snapshot,
            other => panic!("{other:?}"),
        }
    }

    /// The operation's end and its message.
    async fn finish(&mut self, id: &str, command: SettingsCommand) -> (OperationState, String) {
        let view = self.finish_view(id, command).await;
        (view.operation.state, view.message.unwrap_or_default())
    }

    async fn finish_view(&mut self, id: &str, command: SettingsCommand) -> SettingsOperationView {
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        self.settings.wait_operation(&op(id)).await.unwrap()
    }

    async fn refresh(&mut self, id: &str) {
        let (state, _) = self
            .finish(
                id,
                SettingsCommand::RefreshSettings(RefreshSettings {
                    operation_id: op(id),
                }),
            )
            .await;
        assert_eq!(state, OperationState::Ready);
    }

    /// A whole-document save of `text` against the revision the snapshot holds.
    async fn save_document(&mut self, id: &str, text: &str) -> (OperationState, String) {
        let expected = self.snapshot().revision;
        self.finish(
            id,
            SettingsCommand::SaveDocument(SaveDocument {
                operation_id: op(id),
                expected_revision: expected,
                text: text.to_owned(),
            }),
        )
        .await
    }
}

fn invalid() -> OperationState {
    OperationState::Failed {
        code: ErrorCode::InvalidRequest,
    }
}

/// The text a form used to build for a save: the profile's routing and/or agents replaced in
/// the file's text, the way the GUI's `SettingsDocument` did it.
fn form_text(
    previous: &str,
    edit: impl FnOnce(&mut config::RoutingConfig, &mut config::AgentsConfig),
) -> String {
    let mut view = config::Config::load_standalone_text(previous).unwrap();
    edit(&mut view.routing, &mut view.agents);
    config::role_profiles_bindings_text(
        previous,
        &[config::RoleProfileBindings {
            profile: None,
            routing: Some(&view.routing),
            agents: Some(&view.agents),
        }],
    )
    .unwrap()
}

// Given: routes nobody names explicitly: one unused, one only reached by the role named after it
// When: each is deleted through a whole-document save
// Then: both saves work, and no explicit binding appears for the implicit user
#[tokio::test(flavor = "multi_thread")]
async fn a_route_without_explicit_users_is_deleted() {
    let mut f = Fixture::new(TWO_ROUTES);
    for (id, route) in [("del-spare", "spare"), ("del-planner", "planner")] {
        let text = form_text(&f.file(), |routing, _| {
            routing.routes.remove(route);
        });
        let (state, message) = f.save_document(id, &text).await;
        assert_eq!(state, OperationState::Ready, "{message}");
        f.refresh(&format!("refresh-{id}")).await;
    }
    let saved = config::Config::load_standalone_text(&f.file()).unwrap();
    assert!(!saved.routing.routes.contains_key("spare"));
    assert!(!saved.routing.routes.contains_key("planner"));
    assert!(saved.agents.roles.planner.models.is_empty());
    assert!(f.file().contains("# the person's note"));
}

// Given: a route that the same profile's role and category chains name explicitly
// When: it is deleted and the references are left
// Then: the core refuses the save as an unknown route, and the file is as it was
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_route_that_explicit_chains_name_is_refused() {
    let mut f = Fixture::new(TWO_ROUTES);
    let before = (f.file(), f.snapshot().revision);
    let text = form_text(&f.file(), |routing, _| {
        routing.routes.remove("fast");
    });
    let (state, message) = f.save_document("del-fast", &text).await;
    assert_eq!(state, invalid());
    assert!(message.contains("unknown route"), "{message}");
    assert_eq!((f.file(), f.snapshot().revision), before);
}

// Given: a drop-in that overrides one of the roles the form edits
// When: another binding of that role is saved
// Then: the save works, the file holds the edit as the file's own, and the drop-in's value is
//       not written into the file
#[tokio::test(flavor = "multi_thread")]
async fn a_role_edit_is_saved_under_a_drop_in_override_without_baking_it_in() {
    let mut f = Fixture::new(&format!("{INCLUDE_ALL}{TWO_ROUTES}"));
    f.drop_in(
        "10-explorer.toml",
        "[agents.explorer]\nmodels = [{ route = \"slow\" }]\n",
    );
    f.refresh("refresh-drop-in").await;
    let text = form_text(&f.file(), |_, agents| {
        agents.explorer.generation.max_tokens = Some(9);
    });
    let (state, message) = f.save_document("edit-explorer", &text).await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let saved = config::Config::load_standalone_text(&f.file()).unwrap();
    assert_eq!(saved.agents.explorer.generation.max_tokens, Some(9));
    assert_eq!(saved.agents.explorer.models[0].route, "fast");
}

// Given: a drop-in whose explicit chain names a route of the file
// When: the route is renamed in the file's own text
// Then: the composed configuration is invalid, so the save is refused for the dangling
//       reference, and neither the file nor the drop-in changed
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_that_leaves_a_drop_in_reference_dangling_is_refused() {
    let mut f = Fixture::new(&format!("{INCLUDE_ALL}{TWO_ROUTES}"));
    f.drop_in(
        "10-reviewer.toml",
        "[agents.reviewer]\nmodels = [{ route = \"spare\" }]\n",
    );
    f.refresh("refresh-drop-in").await;
    let before = (f.file(), f.snapshot().revision);
    let text = form_text(&f.file(), |routing, agents| {
        let candidates = routing.routes.remove("spare").unwrap();
        routing.routes.insert("renamed".into(), candidates);
        config::types::agents::rename_route_refs(
            agents,
            &[("spare".to_owned(), "renamed".to_owned())].into(),
        );
    });
    let (state, message) = f.save_document("rename-spare", &text).await;
    assert_eq!(state, invalid());
    assert!(message.contains("unknown route"), "{message}");
    assert_eq!((f.file(), f.snapshot().revision), before);
    assert!(
        std::fs::read_to_string(f.dir.path().join("config.d/10-reviewer.toml"))
            .unwrap()
            .contains("spare")
    );
}

// ---- the typed commands ---------------------------------------------------------

use workbench_protocol::WorkbenchError;

impl Fixture {
    fn binding_view(&self, profile: Option<&str>) -> Result<BindingSettingsView, WorkbenchError> {
        match self.host.handle_query(
            &SessionId::new("session").unwrap(),
            &Query::Settings(SettingsQuery::GetBindingSettings {
                profile: profile.map(Into::into),
            }),
            &workbench_host::provenance::local_desktop(),
        )? {
            QueryReply::Settings(SettingsReply::BindingSettings(view)) => Ok(*view),
            other => panic!("{other:?}"),
        }
    }

    fn revision(&self) -> SettingsRevision {
        self.snapshot().revision
    }

    async fn save_route(
        &mut self,
        id: &str,
        profile: &str,
        original: Option<&str>,
        name: &str,
        candidates: Vec<RouteCandidate>,
    ) -> (OperationState, String) {
        self.save_routing(id, profile, vec![edit(original, name, candidates)])
            .await
    }

    async fn save_routing(
        &mut self,
        id: &str,
        profile: &str,
        edits: Vec<RouteEdit>,
    ) -> (OperationState, String) {
        let expected_revision = self.revision();
        self.finish(
            id,
            SettingsCommand::SaveRouting(SaveRouting {
                operation_id: op(id),
                expected_revision,
                profile: profile.into(),
                edits,
            }),
        )
        .await
    }

    async fn delete_route(
        &mut self,
        id: &str,
        profile: &str,
        name: &str,
    ) -> (OperationState, String) {
        let expected_revision = self.revision();
        self.finish(
            id,
            SettingsCommand::DeleteRoute(DeleteRoute {
                operation_id: op(id),
                expected_revision,
                profile: profile.into(),
                name: name.into(),
            }),
        )
        .await
    }

    async fn save_role(
        &mut self,
        id: &str,
        role: &str,
        binding: BindingValue,
        categories: Vec<CategoryBinding>,
    ) -> (OperationState, String) {
        let expected_revision = self.revision();
        self.finish(
            id,
            SettingsCommand::SaveRoleBinding(Box::new(SaveRoleBinding {
                operation_id: op(id),
                expected_revision,
                profile: "default".into(),
                role: role.into(),
                binding,
                categories,
            })),
        )
        .await
    }

    async fn create_profile(
        &mut self,
        id: &str,
        source: &str,
        name: &str,
    ) -> (OperationState, String) {
        let expected_revision = self.revision();
        self.finish(
            id,
            SettingsCommand::CreateRoleProfile(CreateRoleProfile {
                operation_id: op(id),
                expected_revision,
                source: source.into(),
                name: name.into(),
            }),
        )
        .await
    }

    async fn delete_profile(&mut self, id: &str, name: &str) -> (OperationState, String) {
        let expected_revision = self.revision();
        self.finish(
            id,
            SettingsCommand::DeleteRoleProfile(DeleteRoleProfile {
                operation_id: op(id),
                expected_revision,
                name: name.into(),
            }),
        )
        .await
    }

    /// The bytes of the file and the revision: what a refused command must leave alone.
    fn state(&self) -> (String, SettingsRevision) {
        (self.file(), self.revision())
    }
}

fn edit(original: Option<&str>, name: &str, candidates: Vec<RouteCandidate>) -> RouteEdit {
    RouteEdit {
        original_name: original.map(Into::into),
        name: name.into(),
        candidates,
    }
}

fn candidate(profile: &str, model: Option<&str>) -> RouteCandidate {
    RouteCandidate {
        provider_profile: profile.into(),
        model: model.map(Into::into),
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

fn chain(routes: &[&str]) -> BindingValue {
    BindingValue {
        models: routes
            .iter()
            .map(|route| ChainEntry {
                when_unavailable: Default::default(),
                preset: None,
                route: (*route).into(),
                reasoning_effort: None,
            })
            .collect(),
        ..BindingValue::default()
    }
}

fn saved(f: &Fixture) -> config::Config {
    config::Config::load_standalone_text(&f.file()).unwrap()
}

fn role<'a>(view: &'a BindingSettingsView, address: &str) -> &'a RoleBinding {
    view.roles.iter().find(|role| role.role == address).unwrap()
}

// Given: a saved file / When: the view is read / Then: it holds what the screens show, from the
// very file the snapshot quotes, and an unknown profile is not found
#[tokio::test(flavor = "multi_thread")]
async fn the_view_shows_the_profile_of_the_saved_file() {
    let f = Fixture::new(TWO_ROUTES);
    let view = f.binding_view(None).unwrap();
    assert_eq!(view.revision, f.snapshot().revision);
    assert_eq!(view.profile, "default");
    assert_eq!(view.profiles, ["default"]);
    assert_eq!(view.problem, None);
    let names: Vec<_> = view
        .routes
        .iter()
        .map(|route| route.name.as_str())
        .collect();
    assert_eq!(names, ["fast", "planner", "slow", "spare"]);
    let fast = view
        .routes
        .iter()
        .find(|route| route.name == "fast")
        .unwrap();
    assert_eq!(fast.explicit_users, ["explorer", "worker.categories.wide"]);
    assert!(fast.fits_conversation && !fast.fits_image_generation);
    assert_eq!(fast.candidates[0].kind, Some(ModelKind::Chat));
    assert!(fast.efforts.contains(&"high".to_owned()));
    let planner = view
        .routes
        .iter()
        .find(|route| route.name == "planner")
        .unwrap();
    assert_eq!(planner.implicit_users, ["roles.planner"]);
    assert_eq!(view.providers[0].name, "local");
    assert_eq!(
        role(&view, "worker")
            .binding
            .generation
            .temperature
            .as_deref(),
        Some("0.2")
    );
    assert_eq!(
        role(&view, "worker").binding.models[0]
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    let wide = role(&view, "worker")
        .categories
        .iter()
        .find(|category| category.category == "wide")
        .unwrap();
    assert_eq!(wide.binding.preset.as_deref(), Some("careful"));
    assert!(role(&view, "explorer").categories.is_empty());
    assert_eq!(
        f.binding_view(Some("gone")).unwrap_err().code,
        ErrorCode::NotFound
    );
}

// Given: the default configuration, then a second profile / When: each view is read
// Then: both list the same roles, in order, each with the same categories
#[tokio::test(flavor = "multi_thread")]
async fn every_profile_lists_the_same_roles_and_categories_in_order() {
    const EXPECTED: [(&str, &[&str]); 11] = [
        ("orchestrator", &[]),
        ("explorer", &[]),
        (
            "worker",
            &[
                "quick",
                "wide",
                "focused",
                "module-fix",
                "visual",
                "writing",
                "research",
                "lesson",
            ],
        ),
        (
            "reviewer",
            &["plan-review", "tool-execution", "lesson_review"],
        ),
        ("roles.web_researcher", &[]),
        ("roles.planner", &[]),
        ("roles.advisor", &["requirements", "optimization"]),
        ("roles.multimodal_looker", &[]),
        ("roles.evaluator", &[]),
        ("roles.compactor", &[]),
        ("roles.image_generator", &[]),
    ];
    fn listed(view: &BindingSettingsView) -> Vec<(&str, Vec<&str>)> {
        view.roles
            .iter()
            .map(|role| {
                let categories = role.categories.iter().map(|c| c.category.as_str());
                (role.role.as_str(), categories.collect())
            })
            .collect()
    }
    let expected: Vec<_> = EXPECTED
        .iter()
        .map(|(role, categories)| (*role, categories.to_vec()))
        .collect();
    let mut f = Fixture::new("");
    assert_eq!(listed(&f.binding_view(None).unwrap()), expected);
    let (state, message) = f.create_profile("create-extra", "default", "extra").await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(listed(&f.binding_view(Some("extra")).unwrap()), expected);
}

// Given: a file that does not load / When: the view is read / Then: it says why and has nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_does_not_load_has_no_view_to_edit() {
    let f = Fixture::new("version = [");
    let view = f.binding_view(None).unwrap();
    assert_eq!(view.problem, Some(SettingsProblem::InvalidConfig));
    assert!(view.routes.is_empty() && view.roles.is_empty() && view.providers.is_empty());
}

// Given: two routes / When: one is edited, another added, and a clashing add is tried
// Then: only the edited route changes, the comment and the cooldown are kept, the save is
// applied by itself, and a name that is taken is refused with the file untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_route_is_edited_and_added_without_touching_the_rest() {
    let mut f = Fixture::new(TWO_ROUTES);
    let applied = f.snapshot().applied_revision;
    let (state, message) = f
        .save_route(
            "edit-fast",
            "default",
            Some("fast"),
            "fast",
            vec![candidate("local", Some("n"))],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let config = saved(&f);
    assert_eq!(config.routing.routes["fast"][0].model.as_deref(), Some("n"));
    assert_eq!(config.routing.routes["slow"][0].model.as_deref(), Some("n"));
    assert_eq!(config.routing.cooldown.quota_secs, 7);
    assert!(f.file().contains("# the person's note"));
    // The save applied itself: the revision it wrote is the applied one.
    assert_eq!(f.snapshot().applied_revision, Some(f.snapshot().revision));
    assert_ne!(f.snapshot().applied_revision, applied);
    assert!(!f.snapshot().pending_apply());

    let (state, message) = f
        .save_route(
            "add-extra",
            "default",
            None,
            "extra",
            vec![candidate("local", None)],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert!(saved(&f).routing.routes.contains_key("extra"));

    let before = f.state();
    for (id, original, name) in [
        ("clash-add", None, "slow"),
        ("clash-rename", Some("fast"), "slow"),
    ] {
        let (state, message) = f
            .save_route(
                id,
                "default",
                original,
                name,
                vec![candidate("local", None)],
            )
            .await;
        assert_eq!(state, invalid(), "{message}");
        assert!(message.contains("unique"), "{message}");
        assert_eq!(f.state(), before);
    }
}

// Given: a route with explicit users, an implicit user and an unrelated route
// When: it is renamed
// Then: the explicit role and category chains follow in the same write, the implicit user and
// the other routes do not move, and the other drafts' values stay
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_moves_the_explicit_references_in_one_write() {
    let mut f = Fixture::new(&format!(
        "{TWO_ROUTES}\n[core.restart.targets.next]\npath = '/usr/bin/true'\n"
    ));
    let (state, message) = f
        .save_route(
            "rename-fast",
            "default",
            Some("fast"),
            "quick",
            vec![candidate("local", None)],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let config = saved(&f);
    assert!(
        config.routing.routes.contains_key("quick") && !config.routing.routes.contains_key("fast")
    );
    assert_eq!(config.agents.explorer.models[0].route, "quick");
    assert_eq!(
        config.agents.worker.categories["wide"].models[0].route,
        "quick"
    );
    assert_eq!(config.agents.worker.base.models[0].route, "slow");
    assert_eq!(
        config.agents.worker.base.models[0]
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    assert_eq!(
        config.agents.worker.categories["wide"]
            .generation
            .max_tokens,
        Some(4000)
    );
    assert!(config.routing.routes.contains_key("planner"));
    assert!(config.agents.roles.planner.models.is_empty());
    assert!(f.file().contains("core.restart.targets.next"));
    assert!(f.file().contains("# the person's note"));
}

// Given: routes with and without explicit users / When: each is deleted
// Then: an unused one and an implicit-only one are deleted (no binding is made for the implicit
// user), one that explicit chains name is refused as an unknown route with the file untouched,
// and pointing the chains elsewhere first lets it go
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_route_leaves_the_references_and_the_core_refuses_dangling_ones() {
    let mut f = Fixture::new(TWO_ROUTES);
    for (id, name) in [("del-spare", "spare"), ("del-planner", "planner")] {
        let (state, message) = f.delete_route(id, "default", name).await;
        assert_eq!(state, OperationState::Ready, "{message}");
    }
    let config = saved(&f);
    assert!(
        !config.routing.routes.contains_key("spare")
            && !config.routing.routes.contains_key("planner")
    );
    assert!(config.agents.roles.planner.models.is_empty());

    let before = f.state();
    let (state, message) = f.delete_route("del-fast", "default", "fast").await;
    assert_eq!(state, invalid());
    assert!(message.contains("unknown route"), "{message}");
    assert_eq!(f.state(), before);

    let (state, message) = f.delete_route("del-gone", "default", "gone").await;
    assert_eq!(state, invalid(), "{message}");
    assert_eq!(f.state(), before);

    let (state, message) = f
        .save_role("repoint-explorer", "explorer", chain(&["slow"]), vec![])
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let view = f.binding_view(None).unwrap();
    let deep_users = &view
        .routes
        .iter()
        .find(|route| route.name == "fast")
        .unwrap()
        .explicit_users;
    assert_eq!(deep_users, &["worker.categories.wide".to_owned()]);
}

// Given: a worker with a category / When: the worker is saved with new values
// Then: its chain, generation and category override are written, other roles are untouched, an
// emptied category disappears, and zero and unset temperatures are different values
#[tokio::test(flavor = "multi_thread")]
async fn a_role_is_saved_with_its_categories_only() {
    let mut f = Fixture::new(TWO_ROUTES);
    let mut worker = chain(&["slow"]);
    worker.models[0].reasoning_effort = Some("high".into());
    worker.generation.temperature = Some("0".into());
    let wide = CategoryBinding {
        category: "wide".into(),
        binding: BindingValue {
            preset: None,
            generation: GenerationOverrides {
                temperature: None,
                max_tokens: Some(4000),
            },
            ..chain(&["fast"])
        },
    };
    let (state, message) = f
        .save_role("save-worker", "worker", worker, vec![wide])
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let config = saved(&f);
    assert_eq!(config.agents.worker.base.generation.temperature, Some(0.0));
    assert_eq!(config.agents.worker.categories["wide"].preset, None);
    assert_eq!(config.agents.explorer.models[0].route, "fast");
    let view = f.binding_view(None).unwrap();
    assert_eq!(
        role(&view, "worker")
            .binding
            .generation
            .temperature
            .as_deref(),
        Some("0")
    );
    assert_eq!(role(&view, "explorer").binding.generation.temperature, None);

    let (state, message) = f
        .save_role(
            "clear-deep",
            "worker",
            chain(&["slow"]),
            vec![CategoryBinding {
                category: "wide".into(),
                binding: BindingValue::default(),
            }],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert!(!saved(&f).agents.worker.categories.contains_key("wide"));
    assert_eq!(saved(&f).agents.worker.base.generation.temperature, None);
}

// Given: an intake binding on the orchestrator, which the screens do not offer
// When: the orchestrator is saved, then a save names the intake category itself
// Then: the first keeps the intake binding, and the second is refused and writes nothing
#[tokio::test(flavor = "multi_thread")]
async fn role_settings_save_preserves_hidden_intake_category() {
    let mut f = Fixture::new(&format!(
        "{TWO_ROUTES}\n[agents.orchestrator.categories.intake]\nmodels = [{{ route = \"spare\" }}]\n"
    ));
    let view = f.binding_view(None).unwrap();
    assert!(role(&view, "orchestrator").categories.is_empty());

    let (state, message) = f
        .save_role(
            "save-orchestrator",
            "orchestrator",
            chain(&["slow"]),
            vec![],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let config = saved(&f);
    assert_eq!(config.agents.orchestrator.models[0].route, "slow");
    assert_eq!(
        config.agents.orchestrator.categories["intake"].head_route(),
        Some("spare")
    );

    let before = f.state();
    let (state, message) = f
        .save_role(
            "save-intake",
            "orchestrator",
            chain(&["slow"]),
            vec![CategoryBinding {
                category: "intake".into(),
                binding: chain(&["fast"]),
            }],
        )
        .await;
    assert_eq!(state, invalid(), "{message}");
    assert_eq!(f.state(), before);
}

// Given: the two learning categories
// When: the Worker and Reviewer are saved with a route for each, then with an unknown route,
// then with the categories cleared
// Then: each lands under its own key and is shown, the unknown route is refused naming the key,
// and clearing removes the key
#[tokio::test(flavor = "multi_thread")]
async fn the_learning_models_are_saved_shown_and_refused_by_key() {
    let mut f = Fixture::new(TWO_ROUTES);
    let category = |name: &str, binding: BindingValue| CategoryBinding {
        category: name.into(),
        binding,
    };
    for (id, role, name, route) in [
        ("extraction", "worker", "lesson", "fast"),
        ("review", "reviewer", "lesson_review", "slow"),
    ] {
        let (state, message) = f
            .save_role(
                id,
                role,
                chain(&["slow"]),
                vec![category(name, chain(&[route]))],
            )
            .await;
        assert_eq!(state, OperationState::Ready, "{message}");
    }
    let config = saved(&f);
    assert_eq!(
        config.agents.worker.categories["lesson"].binding.models[0].route,
        "fast"
    );
    assert_eq!(
        config.agents.reviewer.categories["lesson_review"].models[0].route,
        "slow"
    );
    let view = f.binding_view(None).unwrap();
    for (address, name, route) in [
        ("worker", "lesson", "fast"),
        ("reviewer", "lesson_review", "slow"),
    ] {
        let shown = role(&view, address)
            .categories
            .iter()
            .find(|c| c.category == name)
            .unwrap();
        assert_eq!(shown.binding.models[0].route, route);
    }

    let before = f.state();
    for (id, role, name) in [
        ("bad-extraction", "worker", "lesson"),
        ("bad-review", "reviewer", "lesson_review"),
    ] {
        let (state, message) = f
            .save_role(
                id,
                role,
                chain(&["slow"]),
                vec![category(name, chain(&["nope"]))],
            )
            .await;
        assert_ne!(state, OperationState::Ready, "{message}");
        assert!(
            message.contains(&format!("agents.{role}.categories.{name}.models")),
            "{message}"
        );
        assert_eq!(f.state(), before, "{id}");
    }

    for (id, role, name) in [
        ("clear-extraction", "worker", "lesson"),
        ("clear-review", "reviewer", "lesson_review"),
    ] {
        let (state, message) = f
            .save_role(
                id,
                role,
                chain(&["slow"]),
                vec![category(name, BindingValue::default())],
            )
            .await;
        assert_eq!(state, OperationState::Ready, "{message}");
    }
    let config = saved(&f);
    assert!(!config.agents.worker.categories.contains_key("lesson"));
    assert!(
        !config
            .agents
            .reviewer
            .categories
            .contains_key("lesson_review")
    );
}

// Given: the advisor / When: its view is read and its binding saved with a category
// Then: the screens offer its own categories only, a saved category lands under
// agents.roles.advisor, and a category of another role or a retired one is refused
#[tokio::test(flavor = "multi_thread")]
async fn the_advisor_offers_and_saves_its_own_categories() {
    let mut f = Fixture::new(TWO_ROUTES);
    let view = f.binding_view(None).unwrap();
    let offered: Vec<_> = role(&view, "roles.advisor")
        .categories
        .iter()
        .map(|category| category.category.as_str())
        .collect();
    assert_eq!(offered, ["requirements", "optimization"]);
    assert!(role(&view, "roles.planner").categories.is_empty());

    let optimization = CategoryBinding {
        category: "optimization".into(),
        binding: chain(&["fast"]),
    };
    let (state, message) = f
        .save_role(
            "save-advisor",
            "roles.advisor",
            chain(&["slow"]),
            vec![optimization],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let config = saved(&f);
    assert_eq!(config.agents.roles.advisor.base.models[0].route, "slow");
    assert_eq!(
        config.agents.roles.advisor.categories["optimization"].models[0].route,
        "fast"
    );
    assert!(
        !config
            .agents
            .roles
            .advisor
            .categories
            .contains_key("requirements")
    );
    let view = f.binding_view(None).unwrap();
    assert_eq!(
        role(&view, "roles.advisor").categories[1].binding.models[0].route,
        "fast"
    );
    assert!(
        view.routes
            .iter()
            .find(|route| route.name == "fast")
            .unwrap()
            .explicit_users
            .contains(&"roles.advisor.categories.optimization".to_owned())
    );

    let (state, message) = f
        .save_route(
            "rename-advisor-route",
            "default",
            Some("fast"),
            "quick",
            vec![candidate("local", None)],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(
        saved(&f).agents.roles.advisor.categories["optimization"].models[0].route,
        "quick",
        "a route rename follows into the advisor's category"
    );
    let (state, message) = f
        .delete_route("delete-advisor-route", "default", "quick")
        .await;
    assert_eq!(state, invalid(), "{message}");
    assert!(message.contains("unknown route"), "{message}");

    let before = f.state();
    for (id, category) in [
        ("other-role", "wide"),
        ("review", "plan-review"),
        ("retired", "deep"),
    ] {
        let (state, message) = f
            .save_role(
                id,
                "roles.advisor",
                chain(&["slow"]),
                vec![CategoryBinding {
                    category: category.into(),
                    binding: chain(&["quick"]),
                }],
            )
            .await;
        assert!(
            matches!(state, OperationState::Failed { .. }),
            "{id}: {message}"
        );
        assert_eq!(f.state(), before, "{id}");
    }
}

// Given: roles and chains that do not fit / When: they are saved
// Then: each is refused with the file untouched: an unknown role, a category of another role, a
// blank route, a chat route for the image generator; a temperature out of range does not get past the wire
#[tokio::test(flavor = "multi_thread")]
async fn a_role_save_that_does_not_fit_is_refused() {
    let mut f = Fixture::new(TWO_ROUTES);
    let before = f.state();
    let category = |name: &str| CategoryBinding {
        category: name.into(),
        binding: chain(&["fast"]),
    };
    for (id, role, binding, categories) in [
        ("unknown", "roles.nobody", chain(&["fast"]), vec![]),
        (
            "wrong-category",
            "explorer",
            chain(&["fast"]),
            vec![category("wide")],
        ),
        (
            "unknown-category",
            "worker",
            chain(&["fast"]),
            vec![category("nope")],
        ),
        ("blank", "explorer", chain(&["  "]), vec![]),
        ("image", "roles.image_generator", chain(&["fast"]), vec![]),
    ] {
        let (state, message) = f.save_role(id, role, binding, categories).await;
        assert!(
            matches!(state, OperationState::Failed { .. }),
            "{id}: {message}"
        );
        assert_eq!(f.state(), before, "{id}");
    }
    let mut hot = chain(&["fast"]);
    hot.generation.temperature = Some("2.5".into());
    let refused = f.host.handle_command(
        Command::Settings(SettingsCommand::SaveRoleBinding(Box::new(
            SaveRoleBinding {
                operation_id: op("hot"),
                expected_revision: f.revision(),
                profile: "default".into(),
                role: "explorer".into(),
                binding: hot,
                categories: vec![],
            },
        ))),
        common::web(),
    );
    assert_eq!(refused.unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(f.state(), before);
}

// Given: a file with profiles / When: a profile is created, edited in, and deleted
// Then: the copy is independent of its source, a reserved, bad or taken name, a missing source and
// the default as a delete target are refused, and an edit of a named profile leaves the default alone
#[tokio::test(flavor = "multi_thread")]
async fn role_profiles_are_created_edited_and_deleted() {
    let mut f = Fixture::new(TWO_ROUTES);
    let (state, message) = f.create_profile("create-cheap", "default", "cheap").await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let view = f.binding_view(Some("cheap")).unwrap();
    assert_eq!(view.profiles, ["default", "cheap"]);
    assert_eq!(view.routes.len(), 4);

    let default_before = f.binding_view(None).unwrap().routes;
    let (state, message) = f
        .save_route(
            "edit-cheap",
            "cheap",
            Some("slow"),
            "slow",
            vec![candidate("local", Some("m"))],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(f.binding_view(None).unwrap().routes, default_before);
    let cheap = f.binding_view(Some("cheap")).unwrap();
    assert_eq!(
        cheap
            .routes
            .iter()
            .find(|route| route.name == "slow")
            .unwrap()
            .candidates[0]
            .model
            .as_deref(),
        Some("m")
    );

    let before = f.state();
    for (id, source, name) in [
        ("reserved", "default", "default"),
        ("bad", "default", "Bad Name"),
        ("taken", "default", "cheap"),
        ("no-source", "gone", "other"),
    ] {
        let (state, message) = f.create_profile(id, source, name).await;
        assert_eq!(state, invalid(), "{id}: {message}");
        assert_eq!(f.state(), before, "{id}");
    }
    for (id, name) in [("delete-default", "default"), ("delete-gone", "gone")] {
        let (state, message) = f.delete_profile(id, name).await;
        assert_eq!(state, invalid(), "{id}: {message}");
        assert_eq!(f.state(), before, "{id}");
    }
    let (state, message) = f.delete_profile("delete-cheap", "cheap").await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(
        f.binding_view(Some("cheap")).unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(f.binding_view(None).unwrap().routes, default_before);
}

// Given: a drop-in that overrides a role / When: another binding of it is saved through the typed
// command, and a route a drop-in chain names is renamed
// Then: the first is saved without the drop-in's value written into the file, the second is refused
// as an unknown route with the file and the drop-in untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_drop_in_override_neither_blocks_nor_is_baked_into_a_typed_save() {
    let mut f = Fixture::new(&format!("{INCLUDE_ALL}{TWO_ROUTES}"));
    f.drop_in(
        "10-explorer.toml",
        "[agents.explorer]\nmodels = [{ route = \"slow\" }]\n",
    );
    f.drop_in(
        "20-reviewer.toml",
        "[agents.reviewer]\nmodels = [{ route = \"spare\" }]\n",
    );
    f.refresh("refresh-drop-ins").await;
    let mut explorer = chain(&["fast"]);
    explorer.generation.max_tokens = Some(9);
    let (state, message) = f
        .save_role("edit-explorer", "explorer", explorer, vec![])
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(saved(&f).agents.explorer.generation.max_tokens, Some(9));
    assert_eq!(saved(&f).agents.explorer.models[0].route, "fast");

    let before = f.state();
    let (state, message) = f
        .save_route(
            "rename-spare",
            "default",
            Some("spare"),
            "renamed",
            vec![candidate("local", None)],
        )
        .await;
    assert_eq!(state, invalid());
    assert!(message.contains("unknown route"), "{message}");
    assert_eq!(f.state(), before);
    assert!(
        std::fs::read_to_string(f.dir.path().join("config.d/20-reviewer.toml"))
            .unwrap()
            .contains("spare")
    );
}

// Given: a revision that was already used / When: two edits quote it / Then: one wins and the other is
// stale, whatever the command
#[tokio::test(flavor = "multi_thread")]
async fn two_edits_of_one_revision_end_as_one_success_and_one_stale() {
    let mut f = Fixture::new(TWO_ROUTES);
    let revision = f.revision();
    let first = SettingsCommand::DeleteRoute(DeleteRoute {
        operation_id: op("first"),
        expected_revision: revision.clone(),
        profile: "default".into(),
        name: "spare".into(),
    });
    let second = SettingsCommand::DeleteRoute(DeleteRoute {
        operation_id: op("second"),
        expected_revision: revision,
        profile: "default".into(),
        name: "planner".into(),
    });
    assert_eq!(f.finish("first", first).await.0, OperationState::Ready);
    let (state, _) = f.finish("second", second).await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::StaleRevision
        }
    );
    assert!(saved(&f).routing.routes.contains_key("planner"));
}

// Given: a file nearly at the size limit / When: an edit would take it past it
// Then: the edit is refused as it is, and the file is untouched
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_that_makes_the_file_too_large_is_refused() {
    let padding = "# padding padding padding padding padding padding padding padding\n";
    let mut text = TWO_ROUTES.to_owned();
    while text.len() + padding.len() < MAX_DOCUMENT_BYTES - 40 {
        text.push_str(padding);
    }
    let mut f = Fixture::new(&text);
    let view = f.binding_view(None).unwrap();
    assert_eq!(view.problem, None);
    let before = f.state();
    let (state, message) = f
        .save_route(
            "grow",
            "default",
            None,
            "grown",
            vec![candidate("local", Some("m")); 8],
        )
        .await;
    assert_eq!(state, invalid(), "{message}");
    assert!(message.contains("too large"), "{message}");
    assert_eq!(f.state(), before);
}

const EFFORT_FILE: &str = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = [{ id = "m", enabled = true, effort_levels = ["low", "high"] }, "n"]
default_model = "m"

[providers.api]
type = "anthropic"
api_key_env = "KEY2"
models = ["claude-opus-4-6"]
default_model = "claude-opus-4-6"

[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-opus-4-6", { id = "claude-sonnet-4-6", enabled = true, effort_levels = ["low", "not-a-level"] }]
default_model = "claude-opus-4-6"

[routing.routes]
written = [{ profile = "local" }]
common = [{ profile = "local", model = "n" }]
union = [{ profile = "local" }, { profile = "local", model = "n" }]
api = [{ profile = "api" }]
claude = [{ profile = "claude" }, { profile = "claude", model = "claude-sonnet-4-6" }]
"#;

// Given: routes over profiles of different kinds
// When: the view lists the effort levels each route accepts
// Then: levels written for the model win, the common set stands in for the rest, a union keeps the
// candidates' order without repeats, the Claude API adds nothing and a Claude subscription is the
// SDK option's levels narrowed by what is written
#[tokio::test(flavor = "multi_thread")]
async fn route_efforts_follow_the_models_of_their_candidates() {
    let f = Fixture::new(EFFORT_FILE);
    let view = f.binding_view(None).unwrap();
    assert_eq!(view.problem, None);
    let efforts = |name: &str| {
        view.routes
            .iter()
            .find(|route| route.name == name)
            .unwrap()
            .efforts
            .clone()
    };
    let common = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    assert_eq!(efforts("written"), ["low", "high"]);
    assert_eq!(efforts("common"), common);
    assert_eq!(
        efforts("union"),
        ["low", "high", "none", "minimal", "medium", "xhigh", "max"]
    );
    assert!(efforts("api").is_empty());
    // The subscription route offers what the SDK's `effort` option can express (opus-4-6 writes
    // no levels), and the levels written for the other candidate only narrow its own offer.
    let sdk: Vec<String> = providers::provider::claude_agent_sdk::SDK_EFFORTS
        .iter()
        .map(|level| (*level).to_owned())
        .collect();
    assert_eq!(efforts("claude"), sdk);
}

// Given: a snapshot / When: it is read / Then: it carries the template of each kind the screens can
// add, from the configuration crate's defaults and without any credential
#[tokio::test(flavor = "multi_thread")]
async fn the_snapshot_offers_the_templates_of_the_providers_a_screen_can_add() {
    let f = Fixture::new(TWO_ROUTES);
    let templates = f.snapshot().provider_templates;
    let kinds: Vec<_> = templates.iter().map(|template| template.kind).collect();
    assert_eq!(
        kinds,
        [
            ProviderKind::OpenaiCompatible,
            ProviderKind::OpenaiCodex,
            ProviderKind::AnthropicSubscription,
            ProviderKind::Cursor,
            ProviderKind::KimiSubscription,
            ProviderKind::OpencodeGo,
            ProviderKind::Neuralwatt,
            ProviderKind::Anthropic,
            ProviderKind::Openai,
            ProviderKind::Openrouter,
        ]
    );
    let (kimi, gateways) = (&templates[4], &templates[5..7]);
    assert_eq!(kimi.name_prefix, "kimi");
    assert_eq!(
        kimi.base_url,
        config::types::provider::KIMI_DEFAULT_BASE_URL
    );
    assert_eq!(
        kimi.default_model,
        config::types::provider::KIMI_DEFAULT_MODEL
    );
    assert!(templates[0].base_url.is_empty() && templates[0].models.is_empty());
    // A hosted gateway names the variable its key is documented under; no other kind does.
    assert_eq!(
        gateways
            .iter()
            .map(|template| template.credential_env.as_deref())
            .collect::<Vec<_>>(),
        [Some("OPENCODE_API_KEY"), Some("NEURALWATT_API_KEY")]
    );
    assert!(templates[..5].iter().all(|t| t.credential_env.is_none()));
    // Claude API (an Anthropic API key) comes last, so the kinds before it keep their order.
    let claude_api = &templates[7];
    assert_eq!(claude_api.name_prefix, "claude-api");
    assert_eq!(
        claude_api.base_url,
        config::types::provider::CLAUDE_DEFAULT_BASE_URL
    );
    assert_eq!(
        claude_api.models,
        [config::types::provider::CLAUDE_DEFAULT_MODEL]
    );
    assert_eq!(
        claude_api.default_model,
        config::types::provider::CLAUDE_DEFAULT_MODEL
    );
    assert_eq!(
        claude_api.credential_env.as_deref(),
        Some("ANTHROPIC_API_KEY")
    );
    // OpenAI API comes after it, again so that no earlier index moves.
    let openai = &templates[8];
    assert_eq!(openai.name_prefix, "openai");
    assert_eq!(
        openai.base_url,
        config::types::provider::OPENAI_DEFAULT_BASE_URL
    );
    assert_eq!(
        openai.default_model,
        config::types::provider::OPENAI_DEFAULT_MODEL
    );
    assert_eq!(
        openai.models,
        config::types::provider::OPENAI_DEFAULT_MODELS
            .iter()
            .map(|id| (*id).to_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(openai.credential_env.as_deref(), Some("OPENAI_API_KEY"));
    // OpenRouter comes last for the same reason; its key is documented under OPENROUTER_API_KEY.
    let openrouter = &templates[9];
    assert_eq!(openrouter.name_prefix, "openrouter");
    assert_eq!(
        openrouter.base_url,
        config::types::provider::OPENROUTER_DEFAULT_BASE_URL
    );
    assert_eq!(
        openrouter.credential_env.as_deref(),
        Some("OPENROUTER_API_KEY")
    );
}

const WITH_IMAGE_MODEL: &str = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = ["m", { id = "img", enabled = true, kind = "image_generation" }]
default_model = "m"

[routing.routes]
chat = [{ profile = "local", model = "m" }]
art = [{ profile = "local", model = "img" }]

[agents.explorer]
models = [{ route = "chat" }]
"#;

// Given: a provider with a chat model and an image-generation model
// When: a route mixing the two kinds, a chat role on the image route, and the image generator on a
// chat route are saved through the typed commands
// Then: each is refused with the file and revision unchanged, while the image generator accepts none of those on this provider
// (the checks the forms did in the screen now belong to the core, #888 routing/role settings)
#[tokio::test(flavor = "multi_thread")]
async fn mixed_routes_and_chains_of_the_wrong_kind_are_refused_by_the_core() {
    let mut f = Fixture::new(WITH_IMAGE_MODEL);
    let before = f.state();
    let (state, message) = f
        .save_route(
            "mixed",
            "default",
            None,
            "both",
            vec![
                candidate("local", Some("m")),
                candidate("local", Some("img")),
            ],
        )
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{message}");
    assert_eq!(f.state(), before);
    let (state, message) = f
        .save_role("image-on-chat-role", "explorer", chain(&["art"]), vec![])
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{message}");
    assert_eq!(f.state(), before);
    let (state, message) = f
        .save_role(
            "chat-on-image-role",
            "roles.image_generator",
            chain(&["chat"]),
            vec![],
        )
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{message}");
    assert_eq!(f.state(), before);
    let (state, message) = f
        .save_role(
            "image-on-image-role",
            "roles.image_generator",
            chain(&["art"]),
            vec![],
        )
        .await;
    // An openai-compatible profile cannot generate images, whatever the model's kind says.
    assert!(matches!(state, OperationState::Failed { .. }), "{message}");
    assert!(message.contains("cannot generate images"), "{message}");
    assert_eq!(f.state(), before);
}

// Given: a role saved with a temperature that the plain text cannot hold within the wire bound
// When: the view is read and the value it shows is sent again
// Then: the form stays editable (the view is not "too large"), shows the exponent text, and the
// resend is accepted and leaves the number as it was
#[tokio::test(flavor = "multi_thread")]
async fn a_tiny_temperature_round_trips_through_save_view_and_resend() {
    let mut f = Fixture::new(TWO_ROUTES);
    let mut binding = chain(&["fast"]);
    binding.generation.temperature = Some("1e-50".into());
    let (state, message) = f.save_role("tiny", "explorer", binding, vec![]).await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let view = f.binding_view(None).unwrap();
    assert_eq!(view.problem, None, "the file stays editable");
    let shown = role(&view, "explorer").binding.clone();
    assert_eq!(shown.generation.temperature.as_deref(), Some("1e-50"));
    let (state, message) = f
        .save_role("resend", "explorer", shown.clone(), vec![])
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let again = f.binding_view(None).unwrap();
    assert_eq!(role(&again, "explorer").binding, shown);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_save_and_rename_worker_review_models_accepting_overlap() {
    let mut f = Fixture::new(TWO_ROUTES);
    f.refresh("refresh-review-chains").await;
    let mut worker = role(&f.binding_view(None).unwrap(), "worker").clone();
    worker.binding.review_models = chain(&["spare"]).models;
    worker.binding.review_models[0].preset = Some("role-reviewer-gpt".into());
    worker.binding.models[0].preset = Some("role-worker".into());
    worker
        .binding
        .family_presets
        .insert("gpt".into(), "family-gpt".into());
    worker
        .categories
        .iter_mut()
        .find(|c| c.category == "wide")
        .unwrap()
        .binding
        .review_models = chain(&["slow"]).models;
    worker
        .categories
        .iter_mut()
        .find(|c| c.category == "quick")
        .unwrap()
        .binding
        .review_models = chain(&["slow"]).models;
    let (state, message) = f
        .save_role(
            "save-review",
            "worker",
            worker.binding.clone(),
            worker.categories.clone(),
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let view = f.binding_view(None).unwrap();
    assert_eq!(role(&view, "worker"), &worker);

    let before = f.state();
    let (state, message) = f
        .delete_route("delete-used-review", "default", "spare")
        .await;
    assert_eq!(state, invalid(), "{message}");
    assert!(message.contains("review_models"), "{message}");
    assert_eq!(f.state(), before);

    let (state, message) = f
        .save_route(
            "rename-review",
            "default",
            Some("spare"),
            "opposing",
            vec![candidate("local", None)],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let view = f.binding_view(None).unwrap();
    let saved = &role(&view, "worker").binding;
    assert_eq!(saved.review_models[0].route, "opposing");
    assert_eq!(
        saved.review_models[0].preset.as_deref(),
        Some("role-reviewer-gpt")
    );
    assert_eq!(saved.models[0].preset.as_deref(), Some("role-worker"));
    assert_eq!(saved.family_presets["gpt"], "family-gpt");

    worker.binding.review_models = chain(&["slow"]).models;
    let (state, message) = f
        .save_role(
            "save-overlap",
            "worker",
            worker.binding.clone(),
            worker.categories.clone(),
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let view = f.binding_view(None).unwrap();
    let saved = role(&view, "worker");
    assert_eq!(saved.binding.models[0].route, "slow");
    assert_eq!(saved.binding.review_models[0].route, "slow");
    assert_eq!(saved, &worker);
}

// Given: routes that are edited, renamed twice and added in one batch, among others the batch
//        does not name
// When: the batch is saved
// Then: the file holds every change at one revision (the one the operation reports and the view
//       quotes), the explicit references follow both renames, the candidates keep their order, and
//       the routes the batch does not name, the comment and the cooldown are as they were
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_routes_is_saved_in_one_write() {
    let mut f = Fixture::new(TWO_ROUTES);
    let before = f.revision();
    let expected_revision = before.clone();
    let view = f
        .finish_view(
            "batch",
            SettingsCommand::SaveRouting(SaveRouting {
                operation_id: op("batch"),
                expected_revision,
                profile: "default".into(),
                edits: vec![
                    edit(Some("fast"), "quick", vec![candidate("local", None)]),
                    edit(Some("slow"), "steady", vec![candidate("local", Some("m"))]),
                    edit(Some("spare"), "spare", vec![candidate("local", Some("n"))]),
                    edit(
                        None,
                        "extra",
                        vec![candidate("local", Some("n")), candidate("local", None)],
                    ),
                ],
            }),
        )
        .await;
    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    let written = f.revision();
    assert_ne!(written, before);
    assert_eq!(view.revision, Some(written.clone()));
    assert_eq!(f.binding_view(None).unwrap().revision, written);

    let config = saved(&f);
    let names: Vec<&str> = config.routing.routes.keys().map(String::as_str).collect();
    assert_eq!(names, ["extra", "planner", "quick", "spare", "steady"]);
    assert_eq!(
        config.routing.routes["spare"][0].model.as_deref(),
        Some("n")
    );
    assert_eq!(
        config.routing.routes["steady"][0].model.as_deref(),
        Some("m")
    );
    let order: Vec<Option<&str>> = config.routing.routes["extra"]
        .iter()
        .map(|candidate| candidate.model.as_deref())
        .collect();
    assert_eq!(order, [Some("n"), None]);
    assert_eq!(config.agents.explorer.models[0].route, "quick");
    assert_eq!(
        config.agents.worker.categories["wide"].models[0].route,
        "quick"
    );
    assert_eq!(config.agents.worker.base.models[0].route, "steady");
    assert_eq!(
        config.agents.worker.base.models[0]
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    assert!(config.routing.routes.contains_key("planner"));
    assert!(config.agents.roles.planner.models.is_empty());
    assert_eq!(config.routing.cooldown.quota_secs, 7);
    assert!(f.file().contains("# the person's note"));
}

// Given: a valid first route and, last, one that cannot be saved: an unknown provider, no
//        candidate, a blank name, a name another saved route has, an exchange of two names, a name
//        used twice, a route saved twice, and a route that is gone
// When: each batch is saved
// Then: each is refused naming the route at fault, and the file's bytes and revision are as they
//       were: the valid first route is not written either
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_with_one_route_that_cannot_be_saved_writes_nothing() {
    let mut f = Fixture::new(TWO_ROUTES);
    let before = f.state();
    let first = || edit(Some("spare"), "spare", vec![candidate("local", Some("n"))]);
    let cases: Vec<(&str, Vec<RouteEdit>, &str)> = vec![
        (
            "unknown-provider",
            vec![
                first(),
                edit(None, "ghost-route", vec![candidate("ghost", None)]),
            ],
            "provider profile",
        ),
        (
            "no-candidate",
            vec![first(), edit(None, "empty-route", vec![])],
            "empty-route",
        ),
        (
            "blank-name",
            vec![
                first(),
                edit(Some("planner"), "  ", vec![candidate("local", None)]),
            ],
            "planner",
        ),
        (
            "taken-name",
            vec![first(), edit(None, "slow", vec![candidate("local", None)])],
            "'slow'",
        ),
        (
            "exchange",
            vec![
                edit(Some("fast"), "slow", vec![candidate("local", None)]),
                edit(Some("slow"), "fast", vec![candidate("local", None)]),
            ],
            "already used",
        ),
        (
            "name-twice",
            vec![
                first(),
                edit(None, "dup", vec![candidate("local", None)]),
                edit(None, " dup ", vec![candidate("local", None)]),
            ],
            "'dup'",
        ),
        (
            "route-twice",
            vec![
                first(),
                edit(Some("planner"), "planner-a", vec![candidate("local", None)]),
                edit(Some("planner"), "planner-b", vec![candidate("local", None)]),
            ],
            "'planner'",
        ),
        (
            "gone",
            vec![
                first(),
                edit(Some("gone"), "gone", vec![candidate("local", None)]),
            ],
            "'gone'",
        ),
    ];
    for (id, edits, expected) in cases {
        let (state, message) = f.save_routing(id, "default", edits).await;
        assert_eq!(state, invalid(), "{id}: {message}");
        assert!(message.contains(expected), "{id}: {message}");
        assert_eq!(f.state(), before, "{id}");
    }
    // An empty batch is refused when the command is taken, before any operation exists.
    let refused = f
        .host
        .handle_command(
            Command::Settings(SettingsCommand::SaveRouting(SaveRouting {
                operation_id: op("nothing"),
                expected_revision: f.revision(),
                profile: "default".into(),
                edits: vec![],
            })),
            common::web(),
        )
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(f.state(), before);
}

// Given: a batch whose last route mixes chat and image models
// When: it is saved
// Then: the core refuses it as a whole, and the chat route before it is not written
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_with_a_mixed_route_is_refused_as_a_whole() {
    let mut f = Fixture::new(WITH_IMAGE_MODEL);
    let before = f.state();
    let (state, message) = f
        .save_routing(
            "mixed-batch",
            "default",
            vec![
                edit(None, "good", vec![candidate("local", Some("m"))]),
                edit(
                    None,
                    "both",
                    vec![
                        candidate("local", Some("m")),
                        candidate("local", Some("img")),
                    ],
                ),
            ],
        )
        .await;
    assert!(matches!(state, OperationState::Failed { .. }), "{message}");
    assert_eq!(f.state(), before);
}

// Given: a drop-in chain that names a route of the file
// When: a batch renames an unrelated route and, with it, that route
// Then: the composed configuration is invalid, so the whole batch is refused with the file and the
//       drop-in untouched: the unrelated rename is not written
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_that_leaves_a_drop_in_reference_dangling_writes_nothing() {
    let mut f = Fixture::new(&format!("{INCLUDE_ALL}{TWO_ROUTES}"));
    f.drop_in(
        "10-reviewer.toml",
        "[agents.reviewer]\nmodels = [{ route = \"spare\" }]\n",
    );
    f.refresh("refresh-drop-in").await;
    let before = f.state();
    let (state, message) = f
        .save_routing(
            "dangling-batch",
            "default",
            vec![
                edit(Some("fast"), "quick", vec![candidate("local", None)]),
                edit(Some("spare"), "renamed", vec![candidate("local", None)]),
            ],
        )
        .await;
    assert_eq!(state, invalid());
    assert!(message.contains("unknown route"), "{message}");
    assert_eq!(f.state(), before);
    assert!(
        std::fs::read_to_string(f.dir.path().join("config.d/10-reviewer.toml"))
            .unwrap()
            .contains("spare")
    );
}

// Given: two batches quoting one revision
// When: both are saved
// Then: the first is written whole, and the second is stale and writes none of its routes
#[tokio::test(flavor = "multi_thread")]
async fn two_batches_of_one_revision_end_as_one_success_and_one_stale() {
    let mut f = Fixture::new(TWO_ROUTES);
    let revision = f.revision();
    let batch = |id: &str, names: [&str; 2]| {
        SettingsCommand::SaveRouting(SaveRouting {
            operation_id: op(id),
            expected_revision: revision.clone(),
            profile: "default".into(),
            edits: names
                .iter()
                .map(|name| edit(None, name, vec![candidate("local", None)]))
                .collect(),
        })
    };
    let first = batch("first-batch", ["a1", "a2"]);
    let second = batch("second-batch", ["b1", "b2"]);
    assert_eq!(
        f.finish("first-batch", first).await.0,
        OperationState::Ready
    );
    let written = f.state();
    let (state, _) = f.finish("second-batch", second).await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::StaleRevision
        }
    );
    assert_eq!(f.state(), written, "the stale batch changed nothing");
    let routes = saved(&f).routing.routes;
    assert!(routes.contains_key("a1") && routes.contains_key("a2"));
    assert!(!routes.contains_key("b1") && !routes.contains_key("b2"));
}

// Given: a named profile copied from the default one
// When: a batch with a rename (with a reordered, longer candidate list) and an added route is saved
//       for it
// Then: only that profile changes, in one write: its routes, the candidate order and the explicit
//       references of its chains; the default profile and the rest of the file are as they were
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_for_a_named_profile_changes_only_that_profile() {
    let mut f = Fixture::new(TWO_ROUTES);
    let (state, message) = f.create_profile("create-cheap", "default", "cheap").await;
    assert_eq!(state, OperationState::Ready, "{message}");
    let default_before = f.binding_view(None).unwrap();
    let (state, message) = f
        .save_routing(
            "batch-cheap",
            "cheap",
            vec![
                edit(
                    Some("fast"),
                    "quick",
                    vec![candidate("local", Some("n")), candidate("local", None)],
                ),
                edit(None, "extra", vec![candidate("local", Some("m"))]),
            ],
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{message}");

    let cheap = f.binding_view(Some("cheap")).unwrap();
    let names: Vec<&str> = cheap
        .routes
        .iter()
        .map(|route| route.name.as_str())
        .collect();
    assert_eq!(names, ["extra", "planner", "quick", "slow", "spare"]);
    let quick = cheap
        .routes
        .iter()
        .find(|route| route.name == "quick")
        .unwrap();
    let order: Vec<Option<&str>> = quick
        .candidates
        .iter()
        .map(|candidate| candidate.model.as_deref())
        .collect();
    assert_eq!(order, [Some("n"), None]);
    assert_eq!(quick.explicit_users, ["explorer", "worker.categories.wide"]);
    assert_eq!(
        f.binding_view(Some("cheap")).unwrap().revision,
        f.revision()
    );

    let default_after = f.binding_view(None).unwrap();
    assert_eq!(default_after.routes, default_before.routes);
    assert_eq!(default_after.roles, default_before.roles);
    assert!(f.file().contains("# the person's note"));
}

const CUSTOM_FAST: &str = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = ["m"]
default_model = "m"
SWITCH
[providers.api]
type = "openai"
api_key_env = "OPENAI_KEY"
models = ["gpt-5"]
default_model = "gpt-5"

[routing.routes]
main = [{ profile = "local", model = "m", speed = "fast" }]
"#;

fn custom_fast(switch: &str) -> String {
    CUSTOM_FAST.replace("SWITCH", switch)
}

fn attributes_of(
    view: &BindingSettingsView,
    name: &str,
) -> workbench_protocol::model_attributes::AttributeReach {
    view.providers
        .iter()
        .find(|provider| provider.name == name)
        .unwrap()
        .attributes
}

fn snapshot_fast(f: &Fixture, name: &str) -> bool {
    f.snapshot()
        .providers
        .into_iter()
        .find(|provider| provider.name == name)
        .unwrap()
        .supports_fast
}

// Given: a Custom provider whose `supports_fast` a drop-in overrides, in either direction
// When: the provider screen's snapshot and the Routing view are read from the same file
// Then: Routing agrees with the snapshot (the layered value), a built-in provider is never marked
//       not enabled, and a saved Fast route stays Fast and the file is left as it was
#[tokio::test(flavor = "multi_thread")]
async fn custom_fast_in_routing_follows_the_layered_value_in_both_directions() {
    // (a) the file turns it on, a drop-in turns it off
    let mut f = Fixture::new(&format!(
        "{INCLUDE_ALL}{}",
        custom_fast("supports_fast = true")
    ));
    f.drop_in("10-fast.toml", "[providers.local]\nsupports_fast = false\n");
    f.refresh("refresh-off").await;
    assert!(!snapshot_fast(&f, "local"));
    let view = f.binding_view(None).unwrap();
    assert!(attributes_of(&view, "local").fast_not_enabled);
    assert!(attributes_of(&view, "local").fast);

    // (b) the file says nothing, a drop-in turns it on
    std::fs::write(
        f.dir.path().join("config.toml"),
        format!("{INCLUDE_ALL}{}", custom_fast("")),
    )
    .unwrap();
    f.drop_in("10-fast.toml", "[providers.local]\nsupports_fast = true\n");
    f.refresh("refresh-on").await;
    assert!(snapshot_fast(&f, "local"));
    let view = f.binding_view(None).unwrap();
    assert!(!attributes_of(&view, "local").fast_not_enabled);

    // (c) a built-in provider is never marked not enabled
    assert!(attributes_of(&view, "api").fast);
    assert!(!attributes_of(&view, "api").fast_not_enabled);

    // (d) only the file, Fast off: the saved Fast route is kept, and nothing is written
    let f = Fixture::new(&custom_fast(""));
    let before = f.file();
    let view = f.binding_view(None).unwrap();
    assert!(attributes_of(&view, "local").fast_not_enabled);
    let main = view
        .routes
        .iter()
        .find(|route| route.name == "main")
        .unwrap();
    assert_eq!(
        main.candidates[0].speed,
        workbench_protocol::model_attributes::ModelSpeed::Fast
    );
    assert_eq!(f.file(), before);
}

// ---- image input warnings ---------------------------------------------------

/// models.dev data in a directory of its own, fetched `age` seconds ago.
async fn image_catalog(age: u64, models: serde_json::Value) -> (tempfile::TempDir, u64, Catalog) {
    let dir = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let fetched = now - age;
    let data = serde_json::json!({"fetched_at": fetched, "api": {"acme": {"models": models}}});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    let catalog = catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap();
    (dir, fetched, Arc::new(catalog))
}

type Catalog = Arc<catalog::ModelCatalog>;

fn listed(id: &str, input: &[&str]) -> (String, serde_json::Value) {
    (
        id.to_owned(),
        serde_json::json!({"id": id, "modalities": {"input": input, "output": ["text"]}}),
    )
}

fn image_models() -> serde_json::Value {
    serde_json::Value::Object(
        [
            listed("textonly", &["text"]),
            listed("switched-off", &["text", "image"]),
            listed("switched-on", &["text"]),
            listed("photo", &["text", "image"]),
        ]
        .into_iter()
        .collect(),
    )
}

fn pricing(catalog: Option<Catalog>) -> recorder::pricing::SharedUsagePricing {
    Arc::new(std::sync::RwLock::new(
        recorder::pricing::UsagePricing::new(Default::default(), catalog),
    ))
}

const IMAGE_FILE: &str = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = [
    "mystery",
    "textonly",
    { id = "switched-off", enabled = true, image_input = false },
    { id = "switched-on", enabled = true, image_input = true },
    "photo",
]
default_model = "textonly"

[routing.routes]
looks = [
    { profile = "local", model = "mystery" },
    { profile = "local" },
    { profile = "local", model = "switched-off" },
    { profile = "local", model = "switched-on" },
    { profile = "local", model = "photo" },
]
again = [{ profile = "local", model = "textonly" }]
work = [{ profile = "local", model = "mystery" }, { profile = "local" }]
eyes = [{ profile = "local", model = "photo" }, { profile = "local", model = "switched-off" }]

[agents.roles.multimodal_looker]
models = [{ route = "looks" }, { route = "again" }]

[agents.worker]
models = [{ route = "work" }]
"#;

/// The warnings as (route name, candidate index, status).
fn referenced<'a>(
    view: &'a BindingSettingsView,
    warnings: &[ImageInputWarning],
) -> Vec<(&'a str, u16, ImageInputStatus)> {
    warnings
        .iter()
        .map(|warning| {
            let route = &view.routes[usize::from(warning.route)];
            assert!(usize::from(warning.candidate) < route.candidates.len());
            (route.name.as_str(), warning.candidate, warning.status)
        })
        .collect()
}

// Given: a looker chain of unknown, text-only, switched-off, switched-on and image models, and a
// worker without a visual category / When: the view is read / Then: the models not known to take
// images are listed once per binding by their place in the view, and visual follows the worker;
// with a binding of its own, visual follows that
#[tokio::test(flavor = "multi_thread")]
async fn the_view_warns_about_bound_models_not_known_to_take_images() {
    use ImageInputStatus::{ModelsDevNoImage, SettingFalse, Unknown};
    let (_dir, fetched, catalog) = image_catalog(0, image_models()).await;
    let looker = [
        ("looks", 0, Unknown),
        ("looks", 1, ModelsDevNoImage),
        ("looks", 2, SettingFalse),
    ];

    let f = Fixture::new(IMAGE_FILE);
    f.settings
        .bind_image_catalog(pricing(Some(catalog.clone())));
    let view = f.binding_view(None).unwrap();
    view.validate().unwrap();
    let check = view.image_input.as_ref().unwrap();
    assert_eq!(check.catalog_fetched_at, Some(fetched));
    assert_eq!(referenced(&view, &check.multimodal_looker), looker);
    assert_eq!(
        referenced(&view, &check.visual),
        [("work", 0, Unknown), ("work", 1, ModelsDevNoImage)]
    );

    let own = format!(
        "{IMAGE_FILE}\n[agents.worker.categories.visual]\nmodels = [{{ route = \"eyes\" }}]\n"
    );
    let f = Fixture::new(&own);
    f.settings.bind_image_catalog(pricing(Some(catalog)));
    let view = f.binding_view(None).unwrap();
    let check = view.image_input.as_ref().unwrap();
    assert_eq!(referenced(&view, &check.multimodal_looker), looker);
    assert_eq!(
        referenced(&view, &check.visual),
        [("eyes", 1, SettingFalse)]
    );
}

// Given: bound models that are all set to take images / When: the view is read
// Then: it has no warning field at all
#[tokio::test(flavor = "multi_thread")]
async fn a_view_with_nothing_to_warn_about_is_sent_without_the_field() {
    let text = r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = [{ id = "m", enabled = true, image_input = true }]
default_model = "m"

[routing.routes]
multimodal_looker = [{ profile = "local" }]
worker = [{ profile = "local" }]
"#;
    let f = Fixture::new(text);
    let view = f.binding_view(None).unwrap();
    assert_eq!(view.problem, None);
    let wire = serde_json::to_value(&view).unwrap();
    let mut fields: Vec<_> = wire
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "profile",
            "profiles",
            "providers",
            "revision",
            "roles",
            "routes"
        ]
    );
}

// Given: no models.dev data: none bound, or bound but not loaded / When: the view is read
// Then: every member without a setting is unknown and no fetch time is named
#[tokio::test(flavor = "multi_thread")]
async fn without_models_dev_data_the_members_are_unknown() {
    for bound in [None, Some(pricing(None))] {
        let f = Fixture::new(IMAGE_FILE);
        if let Some(pricing) = bound {
            f.settings.bind_image_catalog(pricing);
        }
        let view = f.binding_view(None).unwrap();
        let check = view.image_input.as_ref().unwrap();
        assert_eq!(check.catalog_fetched_at, None);
        assert_eq!(
            referenced(&view, &check.multimodal_looker),
            [
                ("looks", 0, ImageInputStatus::Unknown),
                ("looks", 1, ImageInputStatus::Unknown),
                ("looks", 2, ImageInputStatus::SettingFalse),
                ("looks", 4, ImageInputStatus::Unknown),
            ]
        );
    }
}

// Given: two bindings that each reach 288 models / When: the view is read
// Then: all 576 warnings are sent and the reply is valid
#[tokio::test(flavor = "multi_thread")]
async fn every_warning_is_sent_however_many_there_are() {
    let models: Vec<String> = (0..18).map(|model| format!("\"m{model}\"")).collect();
    let mut text = String::from("version = 3\n");
    for profile in 0..32 {
        text.push_str(&format!(
            "[providers.p{profile:02}]\ntype = \"openai-compatible\"\n\
             base_url = \"http://localhost:1/v1\"\napi_key_env = \"KEY\"\n\
             models = [{}]\ndefault_model = \"m0\"\n",
            models.join(", ")
        ));
    }
    text.push_str("[routing.routes]\n");
    // 576 distinct (provider, model) pairs in 18 routes of 32 candidates.
    for route in 0..18 {
        let candidates: Vec<String> = (route * 32..(route + 1) * 32)
            .map(|member| {
                format!(
                    "{{ profile = \"p{:02}\", model = \"m{}\" }}",
                    member % 32,
                    member / 32
                )
            })
            .collect();
        text.push_str(&format!("r{route:02} = [{}]\n", candidates.join(", ")));
    }
    let chain = |routes: std::ops::Range<usize>| {
        let entries: Vec<String> = routes
            .map(|route| format!("{{ route = \"r{route:02}\" }}"))
            .collect();
        entries.join(", ")
    };
    text.push_str(&format!(
        "[agents.roles.multimodal_looker]\nmodels = [{}]\n\
         [agents.worker.categories.visual]\nmodels = [{}]\n",
        chain(0..9),
        chain(9..18)
    ));
    let f = Fixture::new(&text);
    let view = f.binding_view(None).unwrap();
    view.validate().unwrap();
    let check = view.image_input.as_ref().unwrap();
    assert_eq!(check.multimodal_looker.len(), 288);
    assert_eq!(check.visual.len(), 288);
}

// Given: a view already read over one models.dev snapshot / When: the price data is replaced,
// and then its files are removed / Then: the next read answers from what is in memory
#[tokio::test(flavor = "multi_thread")]
async fn the_warnings_follow_the_data_in_memory_not_the_files() {
    let (_first_dir, first_at, first) = image_catalog(100, image_models()).await;
    let (second_dir, second_at, second) = image_catalog(
        10,
        serde_json::Value::Object(
            [listed("textonly", &["text", "image"])]
                .into_iter()
                .collect(),
        ),
    )
    .await;
    let f = Fixture::new(IMAGE_FILE);
    let shared = pricing(Some(first));
    f.settings.bind_image_catalog(shared.clone());
    let read = || {
        let view = f.binding_view(None).unwrap();
        assert_eq!(view.problem, None);
        let check = view.image_input.clone().unwrap();
        let looker: Vec<_> = referenced(&view, &check.multimodal_looker)
            .into_iter()
            .map(|(_, candidate, status)| (candidate, status))
            .collect();
        (check.catalog_fetched_at, looker)
    };
    let before = read();
    assert_eq!(before.0, Some(first_at));
    assert_eq!(before.1[1], (1, ImageInputStatus::ModelsDevNoImage));

    *shared.write().unwrap() =
        recorder::pricing::UsagePricing::new(Default::default(), Some(second));
    let after = read();
    assert_eq!(after.0, Some(second_at));
    // `textonly` now takes images, and `photo` is no longer listed.
    assert_eq!(
        after.1,
        [
            (0, ImageInputStatus::Unknown),
            (2, ImageInputStatus::SettingFalse),
            (4, ImageInputStatus::Unknown),
        ]
    );

    drop(second_dir);
    assert_eq!(read(), after);
}
