//! Routing and Agent roles edits of the `settings` area through the production command
//! path. The first group pins what the whole-document save (`save_document`) does with the
//! texts the settings forms used to produce; the typed commands must give the same results.
mod common;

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

[agents.worker.categories.deep]
models = [{ route = "fast" }]
preset = "careful"
generation = { max_tokens = 4000 }
"#;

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
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        let view = self.settings.wait_operation(&op(id)).await.unwrap();
        (view.operation.state, view.message.unwrap_or_default())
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
    let mut f = Fixture::new(TWO_ROUTES);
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
    let mut f = Fixture::new(TWO_ROUTES);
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
