//! A project's role configuration through the production command path: the selection is the
//! `role_profile` key of the project's own file and nothing else changes, the save is checked
//! against the revision and the names the user configuration defines, the project's models are
//! composed from the candidate text before anything is written (so that a project whose models
//! cannot be composed is left exactly as it was), the file is replaced only if nobody changed
//! it meanwhile, nothing is written through a link, and a project is only ever reached through
//! its registered id.
mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        settings::{SettingsArea, SettingsParts},
    },
    commands::CommandService,
    projects::StaticProjects,
};
use workbench_protocol::{
    commands::{Command, CommandDisposition},
    errors::ErrorCode,
    ids::{OperationId, ProjectId},
    namespaces::settings::*,
    operation::OperationState,
};

const USER: &str = r#"version = 3
# the person's note
[providers.local]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "KEY"
models = ["m"]
default_model = "m"

[routing.routes]
fast = [{ profile = "local" }]

[agents.worker]
models = [{ route = "fast" }]

[role_profiles.cheap.routing.routes]
spare = [{ profile = "local" }]

[role_profiles.wide.routing.routes]
spare = [{ profile = "local" }]
"#;

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

type During = Box<dyn FnOnce(&Path) + Send>;

struct Fixture {
    user: tempfile::TempDir,
    first: tempfile::TempDir,
    second: tempfile::TempDir,
    host: CommandHost,
    settings: SettingsArea,
    /// The roots whose models were handed to new runs, once the file was replaced.
    applied: Arc<Mutex<Vec<PathBuf>>>,
    /// The candidate texts the models were composed from.
    composed: Arc<Mutex<Vec<String>>>,
    refuse: Arc<Mutex<Option<String>>>,
    /// Runs while the models are composed: what an editor or another process does between the
    /// save's first read of the file and its replacement.
    during: Arc<Mutex<Option<During>>>,
}

impl Fixture {
    fn new(user_text: &str) -> Self {
        Self::with_projects(user_text, |_| Vec::new())
    }

    /// The two projects of every test, registered by their canonical paths as registration
    /// stores them, and the given ones.
    fn with_projects(
        user_text: &str,
        more: impl FnOnce(&Path) -> Vec<(&'static str, PathBuf)>,
    ) -> Self {
        let user = tempfile::tempdir().unwrap();
        std::fs::write(user.path().join("config.toml"), user_text).unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut projects = StaticProjects::default();
        projects.insert(&common::project(), first.path().canonicalize().unwrap());
        for (id, path) in more(user.path()) {
            projects.insert(&ProjectId::new(id).unwrap(), path);
        }
        projects.insert(
            &ProjectId::new("project-2").unwrap(),
            second.path().canonicalize().unwrap(),
        );
        let applied: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let composed: Arc<Mutex<Vec<String>>> = Arc::default();
        let refuse: Arc<Mutex<Option<String>>> = Arc::default();
        let during: Arc<Mutex<Option<During>>> = Arc::default();
        let (seen, texts, refusal, window) = (
            applied.clone(),
            composed.clone(),
            refuse.clone(),
            during.clone(),
        );
        let hook: workbench_host::areas::ProjectModelsHook =
            Arc::new(move |root: &Path, text: &str| {
                if let Some(change) = window.lock().unwrap().take() {
                    change(root);
                }
                if let Some(message) = refusal.lock().unwrap().clone() {
                    return Err(message);
                }
                texts.lock().unwrap().push(text.to_owned());
                let (seen, root) = (seen.clone(), root.to_path_buf());
                Ok(Box::new(move || seen.lock().unwrap().push(root)))
            });
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service)
            .with_projects(projects)
            .with_lane_sidebar_path(
                user.path().join("sidebar.json"),
                workbench_host::archive_grace::ArchiveGrace::immediate(),
            );
        let source = host.projection().source("settings").unwrap();
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: user.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(|| Ok(())),
            tasks: AreaTasks::new(tokio::runtime::Handle::current()),
            source,
            features: Arc::new(workbench_host::areas::settings::feature_options::Unwired),
            model_fetch: workbench_host::areas::settings::provider_models::ModelFetch::unsupported(
            ),
        })
        .with_project_models(hook);
        let host = host.with_areas(Areas {
            settings: settings.clone(),
            ..Default::default()
        });
        Self {
            user,
            first,
            second,
            host,
            settings,
            applied,
            composed,
            refuse,
            during,
        }
    }

    fn user_file(&self) -> String {
        std::fs::read_to_string(self.user.path().join("config.toml")).unwrap()
    }

    fn project_file(&self, root: &Path) -> Option<String> {
        std::fs::read_to_string(config::project_main_config_path(root)).ok()
    }

    fn root(&self) -> PathBuf {
        self.first.path().canonicalize().unwrap()
    }

    fn view(&self, root: &Path) -> ProjectRoleProfileView {
        self.settings.project_role_profile(root).unwrap()
    }

    async fn select(
        &mut self,
        id: &str,
        project: &str,
        profile: Option<&str>,
        revision: &SettingsRevision,
    ) -> Result<(OperationState, String), workbench_protocol::errors::WorkbenchError> {
        let reply = self.host.handle_command(
            Command::Settings(SettingsCommand::SetProjectRoleProfile(
                SetProjectRoleProfile {
                    operation_id: op(id),
                    project: ProjectId::new(project).unwrap(),
                    profile: profile.map(str::to_owned),
                    expected_project_config_revision: revision.clone(),
                },
            )),
            common::web(),
        )?;
        assert!(matches!(reply.disposition, CommandDisposition::Accepted));
        let view = self.settings.wait_operation(&op(id)).await.unwrap();
        Ok((view.operation.state, view.message.unwrap_or_default()))
    }
}

fn failed_with(state: &OperationState, code: ErrorCode) {
    assert_eq!(*state, OperationState::Failed { code }, "{state:?}");
}

// Given: a user configuration that defines `cheap` and `wide`, and a project with no file
// When: the project selects `cheap`, selects another, and then clears the selection
// Then: only the project's own `role_profile` key changes (the user file, the top-level
//       configuration and the other project stay as they were), the models are applied each
//       time with the project's root, and clearing leaves the project following the user
#[tokio::test(flavor = "multi_thread")]
async fn the_selection_is_one_key_of_the_project_file_and_nothing_else_changes() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let before = f.view(&root);
    assert_eq!(before.selected, None);
    assert_eq!(before.effective, "default");
    assert_eq!(before.candidates, ["cheap", "wide"]);
    assert!(f.project_file(&root).is_none());

    let (state, message) = f
        .select("select-1", "project-1", Some("cheap"), &before.revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(f.user_file(), USER, "a selection defines nothing");
    let text = f.project_file(&root).unwrap();
    assert!(text.contains("role_profile = \"cheap\""), "{text}");
    let selected = f.view(&root);
    assert_eq!(selected.selected.as_deref(), Some("cheap"));
    assert_eq!(selected.effective, "cheap");
    assert_ne!(selected.revision, before.revision);
    assert!(
        f.project_file(f.second.path()).is_none(),
        "the other project has no file"
    );
    assert_eq!(
        f.view(&f.second.path().canonicalize().unwrap()).effective,
        "default"
    );

    let (state, _) = f
        .select("select-2", "project-1", Some("wide"), &selected.revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready);
    let wide = f.view(&root);
    assert_eq!(wide.effective, "wide");

    let (state, _) = f
        .select("clear", "project-1", None, &wide.revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready);
    let cleared = f.view(&root);
    assert_eq!(
        (cleared.selected, cleared.effective.as_str()),
        (None, "default")
    );
    assert!(!f.project_file(&root).unwrap().contains("role_profile"));
    assert_eq!(
        *f.applied.lock().unwrap(),
        [root.clone(), root.clone(), root]
    );
}

// Given: a project file with a comment, other keys and `sandbox.cpu_limit`
// When: a profile is selected and cleared
// Then: the comment, `version` and the CPU limit survive both writes
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_keeps_the_cpu_limit_the_comments_and_the_other_keys() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let path = config::project_main_config_path(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# mine\nversion = 3\n[sandbox]\ncpu_limit = 2\n").unwrap();
    let revision = f.view(&root).revision;
    f.select("a", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    let revision = f.view(&root).revision;
    f.select("b", "project-1", None, &revision).await.unwrap();
    let text = f.project_file(&root).unwrap();
    for kept in ["# mine", "version = 3", "cpu_limit = 2"] {
        assert!(text.contains(kept), "{kept} in {text}");
    }
    assert!(!text.contains("role_profile"), "{text}");
    assert_eq!(
        config::project_cpu_limit(&root).unwrap(),
        std::num::NonZeroU32::new(2)
    );
}

// Given: a project that never selected anything
// When: it is cleared
// Then: no directory and no file appear in the project, and the models are not rebuilt
#[tokio::test(flavor = "multi_thread")]
async fn clearing_what_was_never_selected_writes_nothing() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("none", "project-1", None, &revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready);
    assert!(!root.join(".agents").exists());
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a view read before another writer changed the project's file
// When: the old revision is quoted
// Then: the save is refused as stale and the file is the other writer's
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_revision_writes_nothing() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let old = f.view(&root).revision;
    let path = config::project_main_config_path(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "role_profile = \"wide\"\n").unwrap();
    let (state, _) = f
        .select("stale", "project-1", Some("cheap"), &old)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::StaleRevision);
    assert_eq!(f.project_file(&root).unwrap(), "role_profile = \"wide\"\n");
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: names nobody defines, the reserved `default`, and one that is not a valid name
// When: each is selected
// Then: each is refused as an invalid request and the project has no file
#[tokio::test(flavor = "multi_thread")]
async fn only_names_the_user_configuration_defines_can_be_selected() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let revision = f.view(&root).revision;
    for (index, name) in ["missing", "default", "Bad Name"].into_iter().enumerate() {
        let (state, _) = f
            .select(&format!("bad-{index}"), "project-1", Some(name), &revision)
            .await
            .unwrap();
        failed_with(&state, ErrorCode::InvalidRequest);
    }
    assert!(f.project_file(&root).is_none());
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a name written by hand that the user configuration does not define
// When: the view is read, and then another name is selected
// Then: the view keeps the name, says why the project uses `default`, and the new name replaces it
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_hand_written_name_is_kept_explained_and_replaceable() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let path = config::project_main_config_path(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "role_profile = \"gone\"\n").unwrap();
    let view = f.view(&root);
    assert_eq!(view.selected.as_deref(), Some("gone"));
    assert_eq!(view.effective, "default");
    assert!(view.problem.unwrap().contains("gone"));
    let (state, _) = f
        .select("replace", "project-1", Some("cheap"), &view.revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready);
    assert_eq!(f.view(&root).effective, "cheap");
}

// Given: models that cannot be composed from the selection
// When: it is selected over an existing file, and over no file
// Then: the operation fails with the reason, and the file is as it was (absent stays absent)
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_that_cannot_be_applied_leaves_the_file_as_it_was() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    *f.refuse.lock().unwrap() = Some("route `x` has no provider".into());
    let revision = f.view(&root).revision;
    let (state, message) = f
        .select("a", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    assert!(message.contains("route `x` has no provider"), "{message}");
    assert!(
        f.project_file(&root).is_none(),
        "an absent file stays absent"
    );

    let path = config::project_main_config_path(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# old\nrole_profile = \"wide\"\n").unwrap();
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("b", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    assert_eq!(
        f.project_file(&root).unwrap(),
        "# old\nrole_profile = \"wide\"\n"
    );
}

// Given: an id that is not registered
// When: a selection names it
// Then: the core refuses before any operation starts, and nothing is written anywhere
#[tokio::test(flavor = "multi_thread")]
async fn a_project_that_is_not_registered_is_not_reached() {
    let mut f = Fixture::new(USER);
    let revision = f.view(&f.root()).revision;
    let error = f
        .select("unknown", "project-9", Some("cheap"), &revision)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert!(f.applied.lock().unwrap().is_empty());
    assert!(f.project_file(&f.root()).is_none());
}

// Given: a project whose `.agents` directory is a link to somewhere outside the project
// When: the view is read and a selection is attempted
// Then: nothing is read from or written to the outside place
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_directory_that_leads_outside_the_project_is_not_used() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let outside = tempfile::tempdir().unwrap();
    test_support::files::symlink_dir(outside.path(), root.join(".agents")).unwrap();
    assert!(f.settings.project_role_profile(&root).is_none());
    let revision = config_revision_of_nothing();
    let (state, _) = f
        .select("link", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    assert!(f.applied.lock().unwrap().is_empty());
}

/// The revision of an absent project file: the hash of no bytes.
fn config_revision_of_nothing() -> SettingsRevision {
    use sha2::Digest as _;
    SettingsRevision::from_bytes(&sha2::Sha256::digest([]).into())
}

// Given: the same operation id sent twice with the same request
// When: the second arrives
// Then: it is answered from the first and the models are applied once
#[tokio::test(flavor = "multi_thread")]
async fn the_same_operation_sent_twice_applies_once() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let revision = f.view(&root).revision;
    f.select("once", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    let again = f
        .host
        .handle_command(
            Command::Settings(SettingsCommand::SetProjectRoleProfile(
                SetProjectRoleProfile {
                    operation_id: op("once"),
                    project: common::project(),
                    profile: Some("cheap".into()),
                    expected_project_config_revision: revision,
                },
            )),
            common::web(),
        )
        .unwrap();
    assert!(matches!(
        again.disposition,
        CommandDisposition::AlreadyApplied
    ));
    assert_eq!(f.applied.lock().unwrap().len(), 1);
}

// Given: the user configuration selects `wide` for everyone
// When: a project selects nothing, and then selects `cheap`
// Then: the view says the project follows `wide`; selecting overrides it and clearing returns to it
#[tokio::test(flavor = "multi_thread")]
async fn a_project_without_a_selection_follows_the_user_configuration() {
    let text = USER.replace(
        "# the person's note\n",
        "# the person's note\nrole_profile = \"wide\"\n",
    );
    let mut f = Fixture::new(&text);
    let root = f.root();
    let view = f.view(&root);
    assert_eq!(
        (view.selected.clone(), view.effective.as_str()),
        (None, "wide")
    );
    f.select("a", "project-1", Some("cheap"), &view.revision)
        .await
        .unwrap();
    let view = f.view(&root);
    assert_eq!(view.effective, "cheap");
    f.select("b", "project-1", None, &view.revision)
        .await
        .unwrap();
    assert_eq!(f.view(&root).effective, "wide");
}

fn write_project_file(root: &Path, text: &str) {
    let path = config::project_main_config_path(root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

// Given: a project whose file exists, with a link where an older build kept its restore copy that
//        points at a file outside the project, and models that cannot be composed
// When: a profile is selected
// Then: the save fails with the reason, nothing is written beside or through anything (the
//       outside file and the project's file are as they were), and no model was handed over
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_composition_writes_nothing_so_no_link_can_be_followed() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    write_project_file(&root, "# mine\nversion = 3\n");
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim.txt");
    std::fs::write(&victim, "outside data").unwrap();
    let directory = config::project_main_config_path(&root);
    let directory = directory.parent().unwrap();
    test_support::files::symlink_file(&victim, directory.join("config.toml.restore")).unwrap();
    test_support::files::symlink_file(&victim, directory.join("config.toml.tmp")).unwrap();
    *f.refuse.lock().unwrap() = Some("route `x` has no provider".into());
    let revision = f.view(&root).revision;
    let (state, message) = f
        .select("a", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    assert!(message.contains("route `x` has no provider"), "{message}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "outside data");
    assert_eq!(f.project_file(&root).unwrap(), "# mine\nversion = 3\n");
    let leftovers: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "config.toml")
        .collect();
    assert_eq!(leftovers, ["config.toml.restore", "config.toml.tmp"]);
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a save that read the file and is composing the project's models
// When: somebody else changes the file at that moment (an edit of an existing file; a file
//       created where there was none)
// Then: the save ends as a conflict, the other writer's bytes stay, nothing is left beside
//       the file, and no model is handed over
#[tokio::test(flavor = "multi_thread")]
async fn a_change_made_while_the_models_compose_is_a_conflict_and_is_kept() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    write_project_file(&root, "# mine\nversion = 3\n");
    let revision = f.view(&root).revision;
    *f.during.lock().unwrap() = Some(Box::new(|root| {
        write_project_file(
            root,
            "# hand edit while the save was checking\nversion = 3\n",
        );
    }));
    let (state, _) = f
        .select("edited", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::StaleRevision);
    assert_eq!(
        f.project_file(&root).unwrap(),
        "# hand edit while the save was checking\nversion = 3\n"
    );
    assert!(f.applied.lock().unwrap().is_empty());

    let other = f.second.path().canonicalize().unwrap();
    let revision = f.view(&other).revision;
    *f.during.lock().unwrap() = Some(Box::new(|root| {
        write_project_file(root, "# created by hand\n");
    }));
    let (state, _) = f
        .select("created", "project-2", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::StaleRevision);
    assert_eq!(f.project_file(&other).unwrap(), "# created by hand\n");
    for directory in [&root, &other] {
        let names: Vec<_> = std::fs::read_dir(
            config::project_main_config_path(directory)
                .parent()
                .unwrap(),
        )
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
        assert_eq!(names, ["config.toml"], "no temporary file is left");
    }
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: the project's configuration directory held by a save, which is moved away while the
//        models compose and replaced by a link to a place outside the project
// When: the selection would be written
// Then: the save is a conflict: nothing is written through the held directory or the link,
//       the moved directory keeps its original text, and no model is handed over
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_moved_while_the_models_compose_is_a_conflict() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    write_project_file(&root, "# mine\n");
    let outside = tempfile::tempdir().unwrap();
    let place = outside.path().to_path_buf();
    *f.during.lock().unwrap() = Some(Box::new(move |root| {
        std::fs::rename(root.join(".agents"), root.join(".agents-moved")).unwrap();
        test_support::files::symlink_dir(&place, root.join(".agents")).unwrap();
    }));
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("swap", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::StaleRevision);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    let moved = root.join(".agents-moved/evorch");
    assert_eq!(
        std::fs::read_to_string(moved.join("config.toml")).unwrap(),
        "# mine\n"
    );
    assert_eq!(
        std::fs::read_dir(moved).unwrap().count(),
        1,
        "no temporary file"
    );
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: the same configuration directory replaced, while the models compose, by another plain
//        directory that holds the same text (so that the revision alone cannot tell)
// When: the selection would be written
// Then: the save is a conflict, and neither directory is changed
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_replaced_by_one_with_the_same_text_is_a_conflict() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    write_project_file(&root, "# mine\n");
    *f.during.lock().unwrap() = Some(Box::new(|root| {
        std::fs::rename(root.join(".agents"), root.join(".agents-old")).unwrap();
        write_project_file(root, "# mine\n");
    }));
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("twin", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::StaleRevision);
    assert_eq!(f.project_file(&root).unwrap(), "# mine\n");
    let old = root.join(".agents-old/evorch/config.toml");
    assert_eq!(std::fs::read_to_string(old).unwrap(), "# mine\n");
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a project with no configuration directory yet, whose root is moved away while the
//        models compose and replaced by another directory
// When: the first selection would create the directory
// Then: nothing is created in the moved root, and the save is a conflict
#[tokio::test(flavor = "multi_thread")]
async fn a_root_moved_before_the_directory_is_created_gets_nothing() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let moved = f.second.path().join("moved-root");
    let target = moved.clone();
    *f.during.lock().unwrap() = Some(Box::new(move |root| {
        std::fs::rename(root, &target).unwrap();
        std::fs::create_dir(root).unwrap();
    }));
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("moved", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::StaleRevision);
    assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a registered root, and one of its ancestors, that became links after registration
// When: the view is read and a selection is attempted
// Then: the link's destination is not shown, written or published to
#[tokio::test(flavor = "multi_thread")]
async fn a_registered_root_or_ancestor_that_became_a_link_is_not_followed() {
    let base = tempfile::tempdir().unwrap();
    let base_path = base.path().canonicalize().unwrap();
    let ancestor = base_path.join("ancestor");
    let project = ancestor.join("project");
    std::fs::create_dir_all(&project).unwrap();
    write_project_file(&project, "role_profile = \"wide\"\n");
    let mut f = Fixture::with_projects(USER, |_| vec![("project-3", project.clone())]);
    let revision = f.view(&project).revision;

    let elsewhere = base_path.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    write_project_file(&elsewhere, "role_profile = \"cheap\"\n");

    std::fs::rename(&project, base_path.join("project-moved")).unwrap();
    test_support::files::symlink_dir(&elsewhere, &project).unwrap();
    assert!(f.settings.project_role_profile(&project).is_none());
    let (state, _) = f
        .select("root-link", "project-3", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);

    test_support::files::unlink_dir(&project).unwrap();
    std::fs::rename(base_path.join("project-moved"), &project).unwrap();
    std::fs::rename(&ancestor, base_path.join("ancestor-moved")).unwrap();
    test_support::files::symlink_dir(base_path.join("ancestor-moved"), &ancestor).unwrap();
    assert!(f.settings.project_role_profile(&project).is_none());
    let (state, _) = f
        .select("ancestor-link", "project-3", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);

    assert_eq!(
        f.project_file(&elsewhere).unwrap(),
        "role_profile = \"cheap\"\n"
    );
    assert_eq!(
        f.project_file(&base_path.join("ancestor-moved/project"))
            .unwrap(),
        "role_profile = \"wide\"\n"
    );
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a project registered through its canonical path (what registering through a link
//        stores), a project that is the core's own configuration directory, one inside it, and
//        one that merely contains it
// When: each selects a role configuration
// Then: the first is written where it was registered; the two that would keep their file in
//       the core's directory are refused and not read; the one that contains it works
#[tokio::test(flavor = "multi_thread")]
async fn a_project_inside_the_core_configuration_is_refused() {
    let base = tempfile::tempdir().unwrap();
    let base_path = base.path().canonicalize().unwrap();
    let real = base_path.join("real");
    std::fs::create_dir(&real).unwrap();
    let alias = base_path.join("alias");
    test_support::files::symlink_dir(&real, &alias).unwrap();
    let stored = alias.canonicalize().unwrap();
    let container = std::env::temp_dir().canonicalize().unwrap();
    let mut f = Fixture::with_projects(USER, |user| {
        let user = user.canonicalize().unwrap();
        std::fs::create_dir(user.join("inside")).unwrap();
        vec![
            ("project-3", stored),
            ("project-4", user.clone()),
            ("project-5", user.join("inside")),
            ("project-6", container.clone()),
        ]
    });
    let revision = f.view(&real).revision;
    let (state, message) = f
        .select("alias", "project-3", Some("cheap"), &revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready, "{message}");
    assert!(f.project_file(&real).unwrap().contains("cheap"));

    let user = f.user.path().canonicalize().unwrap();
    for (index, (id, root)) in [
        ("project-4", user.clone()),
        ("project-5", user.join("inside")),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(f.settings.project_role_profile(&root).is_none());
        let (state, _) = f
            .select(
                &format!("core-{index}"),
                id,
                Some("cheap"),
                &config_revision_of_nothing(),
            )
            .await
            .unwrap();
        failed_with(&state, ErrorCode::InvalidRequest);
        assert!(f.project_file(&root).is_none());
    }
    let container = std::env::temp_dir().canonicalize().unwrap();
    assert!(f.settings.project_role_profile(&container).is_some());
}

// Given: a project that has no configuration directory yet, which is replaced by a link to a
//        place outside the project while the models compose
// When: the first selection would create it
// Then: nothing is created outside, and the save fails
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_that_becomes_a_link_before_it_is_created_is_refused() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let outside = tempfile::tempdir().unwrap();
    let place = outside.path().to_path_buf();
    *f.during.lock().unwrap() = Some(Box::new(move |root| {
        test_support::files::symlink_dir(&place, root.join(".agents")).unwrap();
    }));
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("late-link", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: a project file that is a pipe, and one that is a link to a file
// When: the view is read and a selection is attempted
// Then: neither is opened for reading to the end: there is no view, and the save is refused
//       (the pipe has no writer, so a plain read would wait for ever)
#[tokio::test(flavor = "multi_thread")]
async fn only_a_plain_file_is_read() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    let path = config::project_main_config_path(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    #[cfg(unix)]
    test_support::make_fifo(&path);
    #[cfg(windows)]
    std::fs::create_dir(&path).unwrap();
    assert!(f.settings.project_role_profile(&root).is_none());
    let (state, _) = f
        .select(
            "fifo",
            "project-1",
            Some("cheap"),
            &config_revision_of_nothing(),
        )
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    #[cfg(unix)]
    std::fs::remove_file(&path).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&path).unwrap();

    let target = f.second.path().join("real.toml");
    std::fs::write(&target, "role_profile = \"wide\"\n").unwrap();
    test_support::files::symlink_file(&target, &path).unwrap();
    assert!(f.settings.project_role_profile(&root).is_none());
    let (state, _) = f
        .select(
            "link",
            "project-1",
            Some("cheap"),
            &config_revision_of_nothing(),
        )
        .await
        .unwrap();
    failed_with(&state, ErrorCode::InvalidRequest);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "role_profile = \"wide\"\n"
    );
    assert!(f.applied.lock().unwrap().is_empty());
}

// Given: the project's models are composed from the candidate and not from what is on disk
// When: a profile is selected over a file with comments and another key
// Then: the text the models were composed from is the text that was written
#[tokio::test(flavor = "multi_thread")]
async fn the_models_are_composed_from_the_text_that_is_written() {
    let mut f = Fixture::new(USER);
    let root = f.root();
    write_project_file(&root, "# mine\nversion = 3\n[sandbox]\ncpu_limit = 2\n");
    let revision = f.view(&root).revision;
    let (state, _) = f
        .select("same", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready);
    let composed = f.composed.lock().unwrap().clone();
    assert_eq!(composed, [f.project_file(&root).unwrap()]);
    assert!(composed[0].contains("# mine") && composed[0].contains("cpu_limit = 2"));
}

// Given: the reserved setup project, which is not a project anyone can select a role
//        configuration for
// When: a selection names it through the same command path
// Then: the core refuses it before an operation starts, and nothing is written anywhere
#[tokio::test(flavor = "multi_thread")]
async fn the_reserved_setup_project_cannot_select_a_role_configuration() {
    let mut f = Fixture::new(USER);
    let revision = config_revision_of_nothing();
    let error = f
        .select(
            "reserved",
            workbench_protocol::conversation::SETUP_PROJECT_ID,
            Some("cheap"),
            &revision,
        )
        .await
        .unwrap_err();
    assert_ne!(error.code, ErrorCode::Internal, "{error:?}");
    assert!(f.applied.lock().unwrap().is_empty());
    assert!(f.project_file(&f.root()).is_none());
    assert!(
        f.project_file(&f.second.path().canonicalize().unwrap())
            .is_none()
    );
}

// Given: a project whose configuration directory cannot be written to
// When: a selection is made
// Then: the operation fails with the write error, the file is as it was, the models of the
//       project are not replaced, and no temporary file is left behind
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_fails_leaves_the_file_the_models_and_the_directory_as_they_were() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new(USER);
    let root = f.root();
    let directory = root.join(".agents").join("evorch");
    std::fs::create_dir_all(&directory).unwrap();
    #[cfg(windows)]
    let _held = {
        let path = config::project_main_config_path(&root);
        std::fs::write(&path, "").unwrap();
        test_support::files::prevent_replace(&path)
    };
    let revision = f.view(&root).revision;
    #[cfg(unix)]
    let writable = {
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::File::create(directory.join("probe")).is_ok()
    };
    let (state, _) = f
        .select("denied", "project-1", Some("cheap"), &revision)
        .await
        .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    #[cfg(unix)]
    if writable {
        return;
    }
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    let original = cfg!(windows).then(String::new);
    assert_eq!(f.project_file(&root), original);
    assert!(f.applied.lock().unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(&directory).unwrap().count(),
        usize::from(cfg!(windows))
    );
}

// Given: a role configuration that only an included file of the user configuration defines
// When: the project dialog's candidates are read, a project selects it, and the screens try to
//       create a configuration of that name or delete it
// Then: it is a candidate and selectable (the models are composed from the project's candidate
//       text), and the create and delete are refused as that file's, the files untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_an_included_file_defines_is_selectable_and_not_editable() {
    let main = USER.replacen(
        "version = 3\n",
        "version = 3\ninclude = [\"team.toml\"]\n",
        1,
    );
    let team = "[role_profiles.team.routing.routes]\nspare = [{ profile = \"local\" }]\n";
    let mut f = Fixture::with_projects(&main, |user| {
        std::fs::write(user.join("team.toml"), team).unwrap();
        Vec::new()
    });
    let root = f.root();
    let view = f.view(&root);
    assert_eq!(view.candidates, ["cheap", "team", "wide"]);
    let (state, message) = f
        .select("team", "project-1", Some("team"), &view.revision)
        .await
        .unwrap();
    assert_eq!(state, OperationState::Ready, "{message}");
    assert_eq!(f.view(&root).effective, "team");
    assert_eq!(*f.applied.lock().unwrap(), std::slice::from_ref(&root));

    let main_revision = || {
        use sha2::Digest as _;
        SettingsRevision::from_bytes(&sha2::Sha256::digest(f.user_file().as_bytes()).into())
    };
    let revision = main_revision();
    let commands = [
        SettingsCommand::CreateRoleProfile(CreateRoleProfile {
            operation_id: op("create-team"),
            expected_revision: revision.clone(),
            source: "cheap".into(),
            name: "team".into(),
        }),
        SettingsCommand::DeleteRoleProfile(DeleteRoleProfile {
            operation_id: op("delete-team"),
            expected_revision: revision,
            name: "team".into(),
        }),
    ];
    for command in commands {
        let id = command.operation_id().clone();
        f.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        let view = f.settings.wait_operation(&id).await.unwrap();
        failed_with(&view.operation.state, ErrorCode::InvalidRequest);
        let message = view.message.unwrap_or_default();
        assert!(message.contains("team.toml"), "{message}");
    }
    assert_eq!(f.user_file(), main);
    assert_eq!(
        std::fs::read_to_string(f.user.path().join("team.toml")).unwrap(),
        team
    );
}
