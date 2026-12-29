//! Routing, Agent roles and role profiles of Model Settings, drawn and clicked with egui_kittest
//! over the shared actor and a Unix socket against the production core composition
//! (`BootstrappedHost`, real `SettingsArea` and config files); only the model and the per-run
//! sandbox are replaced. The screen holds no TOML: every save is a typed command, and what these
//! tests read back is the file the core wrote and the view the core then sent. Every wait observes
//! a state of the shared client, never a duration.
use async_trait::async_trait;
use egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use gui::core_client::{
    Shared,
    connection::{Action, serve},
    enqueue,
    features::{FeatureId, FeatureView, Selection, settings::SettingsTab},
};
use std::sync::{Arc, Mutex};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};

const CONFIG: &str = "version = 3\n\
# keep this note\n\
[core]\n\
idle_grace_secs = 7\n\
\n\
[providers.local]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['m', 'n']\n\
default_model = 'm'\n\
\n\
[routing.routes]\n\
fast = [{ profile = 'local' }]\n\
planner = [{ profile = 'local', model = 'n' }]\n\
\n\
[agents.explorer]\n\
models = [{ route = 'fast' }]\n";

struct Idle;
#[async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "settings-screen".into()
    }
}

struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

struct Screen {
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    selection: Selection,
}

fn draw(ui: &mut egui::Ui, screen: &mut Screen) {
    let frame = {
        let mut shared = screen.shared.lock().unwrap();
        let Shared {
            features,
            cache,
            capabilities,
            connected,
            ..
        } = &mut *shared;
        let mut pass = features.begin_dock_pass(
            false,
            FeatureView {
                reads_held: false,
                connected: *connected,
                capabilities,
                cache,
                selection: &screen.selection,
            },
        );
        pass.render_tab(FeatureId::Settings, ui);
        pass.render_overlays(ui.ctx());
        pass.finish(ui)
    };
    let mut shared = screen.shared.lock().unwrap();
    for action in frame.actions {
        enqueue(&screen.actions, &mut shared, Action::Feature(action));
    }
}

type Window = Harness<'static, Screen>;

/// Draw until `shown` holds; each wait ends on a change of the shared client.
async fn until(window: &mut Window, shown: impl Fn(&Window) -> bool) {
    let changed = window.state().shared.lock().unwrap().changed.clone();
    loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        window.run_steps(2);
        if shown(window) {
            return;
        }
        notification.await;
    }
}

fn shows(window: &Window, text: &str) -> bool {
    window.query_all_by_label_contains(text).next().is_some()
}

/// The file the core wrote.
fn file(root: &std::path::Path) -> String {
    std::fs::read_to_string(root.join("config.toml")).unwrap()
}

/// Presses the control named `label`, scrolled into view first: the section's body scrolls.
fn click(window: &mut Window, label: &str) {
    window.get_by_label(label).scroll_to_me();
    window.run_steps(2);
    window.get_by_label(label).click();
    window.run_steps(2);
}

/// Drags the handle named `from` to the top of the one named `over`.
fn drag_up(window: &mut Window, from: &str, over: &str) {
    window.get_by_label(from).scroll_to_me();
    window.run_steps(2);
    let start = window.get_by_label(from).rect().center();
    let end = window.get_by_label(over).rect().center_top();
    window.hover_at(start);
    window.step();
    window.drag_at(start);
    window.step();
    window.hover_at(end);
    window.step();
    window.drop_at(end);
    window.run_steps(2);
}

/// Waits until the save ended and the view that holds it is in: nothing is running or unsaved,
/// and the profile control, which is held while the view is awaited, is enabled again.
async fn settled(window: &mut Window) {
    until(window, |w| {
        assert!(
            !shows(w, "Save not confirmed"),
            "with no other writer, the view must confirm the Ready revision"
        );
        !shows(w, "Working")
            && !shows(w, "Unsaved")
            && w.query_by_label("Profile menu")
                .is_some_and(|menu| !menu.accesskit_node().is_disabled())
    })
    .await;
}

/// The configuration the core wrote, as the core loads it.
fn written(root: &std::path::Path) -> config::Config {
    config::Config::load_standalone_text(&file(root)).unwrap()
}

/// Opens the combo box named `combo` and picks `option` in the list it drops down: the entry of
/// the list is the node *labelled* so; a route or role row only repeats the name as text.
fn choose(window: &mut Window, combo: &str, option: &str) {
    window.get_by_label(combo).scroll_to_me();
    window.run_steps(6);
    window.get_by_label(combo).click();
    window.run_steps(4);
    window
        .query_all_by_label(option)
        .find(|node| node.accesskit_node().label().as_deref() == Some(option))
        .unwrap_or_else(|| panic!("the option {option} of {combo}"))
        .click();
    window.run_steps(2);
}

/// Waits until nothing is running and the profile control, held while a view is awaited, is back.
async fn quiet(window: &mut Window) {
    until(window, |w| {
        !shows(w, "Working")
            && w.query_by_label("Profile menu")
                .is_some_and(|menu| !menu.accesskit_node().is_disabled())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn routing_agent_roles_and_profiles_are_saved_by_typed_commands() {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("config.toml"), CONFIG).unwrap();
    std::fs::write(
        root.join("sidebar.json"),
        serde_json::json!({"version":workspace_state::SIDEBAR_SCHEMA_VERSION,"projects":[],"threads":[]}).to_string(),
    )
    .unwrap();
    let boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    // The desktop's shared actor connects over the core's Unix socket.
    let identity = core_instance::ConfigIdentity::new(&root.join("gui-identity")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let socket_backend = backend.clone();
    let serving = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn(evorch_core::unix::connection(
                stream,
                socket_backend.clone(),
                stopped.clone(),
            ));
        }
    });
    let launcher = core_launcher::Launcher::with_socket(
        identity,
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        instance.socket.clone(),
    )
    .unwrap();
    let (actions, rx) = tokio::sync::mpsc::channel(64);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let desktop = tokio::spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));
    let mut window: Window = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(1440.0, 900.0))
        .build_ui_state(
            draw,
            Screen {
                shared: shared.clone(),
                actions: actions.clone(),
                selection: Selection::default(),
            },
        );

    until(&mut window, |w| shows(w, "Saved settings are applied.")).await;
    {
        let mut shared = shared.lock().unwrap();
        shared
            .features
            .settings_mut()
            .expect("the settings feature")
            .open_modal(SettingsTab::Routing);
    }
    until(&mut window, |w| shows(w, "Route fast")).await;
    until(&mut window, |w| shows(w, "Route planner")).await;

    // A rename carries the explicit reference of the explorer with it, in one write, and keeps
    // the rest of the file; saving applies the saved settings.
    click(&mut window, "Route fast");
    click(&mut window, "Rename route fast");
    window
        .get_by_role_and_label(Role::TextInput, "Logical model name")
        .focus();
    window.run_steps(2);
    window
        .get_by_role_and_label(Role::TextInput, "Logical model name")
        .type_text("quick");
    window.run_steps(2);
    click(&mut window, "Accept name");
    // The planner route is edited too (a candidate added): one Save writes both routes.
    click(&mut window, "Route planner");
    click(&mut window, "Add candidate");
    click(&mut window, "Save routing");
    until(&mut window, |w| shows(w, "2 routes saved")).await;
    settled(&mut window).await;
    assert_eq!(written(&root).routing.routes["planner"].len(), 2);
    let renamed = file(&root);
    assert!(renamed.contains("# keep this note"), "{renamed}");
    assert!(renamed.contains("idle_grace_secs = 7"), "{renamed}");
    assert!(renamed.contains("quick"), "{renamed}");
    assert!(!renamed.contains("fast"), "{renamed}");
    assert!(
        renamed.contains("route = 'quick'") || renamed.contains("route = \"quick\""),
        "the explorer's reference followed the rename: {renamed}"
    );
    assert!(
        shows(&window, "Saved settings are applied."),
        "saving a route applies it"
    );
    assert!(shows(&window, "Route quick"));

    // A route only the Planner's role name reaches goes at once; the role then has no route.
    if window.query_by_label("Delete route planner").is_none() {
        click(&mut window, "Route planner");
    }
    click(&mut window, "Delete route planner");
    click(&mut window, "Delete route");
    until(&mut window, |w| shows(w, "Route 'planner' deleted")).await;
    settled(&mut window).await;
    let deleted = file(&root);
    assert!(!deleted.contains("planner"), "{deleted}");
    assert!(deleted.contains("quick"), "{deleted}");

    // A route a chain still names is refused by the core as an unknown route: the reason is
    // shown, nothing in the file changes, and the route stays listed.
    if window.query_by_label("Delete route quick").is_none() {
        click(&mut window, "Route quick");
    }
    click(&mut window, "Delete route quick");
    click(&mut window, "Delete route");
    until(&mut window, |w| shows(w, "unknown route `quick`")).await;
    settled(&mut window).await;
    assert_eq!(file(&root), deleted, "a refused deletion reached the file");
    assert!(shows(&window, "Route quick"));
    assert!(
        shows(&window, "unknown route `quick`"),
        "the core's reason stays on the screen"
    );

    // A new route: named, given a second candidate that is moved first, and saved as typed.
    click(&mut window, "Add route");
    window
        .get_by_role_and_label(Role::TextInput, "Logical model name")
        .focus();
    window.run_steps(2);
    window
        .get_by_role_and_label(Role::TextInput, "Logical model name")
        .type_text("steady");
    window.run_steps(2);
    click(&mut window, "Accept name");
    click(&mut window, "Add candidate");
    choose(&mut window, "steady candidate 2 model override", "n");
    drag_up(&mut window, "Reorder candidate 2", "Reorder candidate 1");
    click(&mut window, "Save routing");
    until(&mut window, |w| shows(w, "Route 'steady' saved")).await;
    settled(&mut window).await;
    let config = written(&root);
    let steady: Vec<_> = config.routing.routes["steady"]
        .iter()
        .map(|candidate| (candidate.profile.as_str(), candidate.model.as_deref()))
        .collect();
    assert_eq!(
        steady,
        [("local", Some("n")), ("local", None)],
        "the candidates are saved in the order they were arranged: {}",
        file(&root)
    );

    // Agent roles: the Planner lost its route; the Explorer's temperature is saved by itself.
    click(&mut window, "Agent Roles");
    until(&mut window, |w| {
        shows(w, "Which route each agent role uses")
    })
    .await;
    window
        .get_by_role_and_label(Role::Button, "Planner")
        .click();
    window.run_steps(2);
    until(&mut window, |w| shows(w, "Undefined (no route)")).await;
    window
        .get_by_role_and_label(Role::Button, "Explorer")
        .click();
    window.run_steps(2);
    window
        .query_all_by_label_contains("ADVANCED")
        .next()
        .expect("the Advanced header")
        .click();
    window.run_steps(2);
    click(&mut window, "Temperature");
    click(&mut window, "Save role");
    until(&mut window, |w| shows(w, "Explorer saved")).await;
    settled(&mut window).await;
    let role = file(&root);
    assert!(role.contains("temperature = 0"), "{role}");
    assert!(role.contains("quick"), "{role}");
    assert!(role.contains("# keep this note"), "{role}");

    // Two roles are edited, and one is saved: the other stays a draft, and is saved on its own.
    choose(&mut window, "Role route", "steady");
    window.get_by_role_and_label(Role::Button, "Worker").click();
    window.run_steps(2);
    click(&mut window, "Edit category wide");
    choose(&mut window, "wide route", "steady");
    click(&mut window, "Save role");
    until(&mut window, |w| shows(w, "Worker saved")).await;
    // The save and its view are in: the Worker is no longer a draft, the Explorer still is.
    until(&mut window, |w| shows(w, "1 other role unsaved")).await;
    let config = written(&root);
    assert_eq!(
        config.agents.worker.categories["wide"].models[0].route,
        "steady"
    );
    assert_eq!(
        config.agents.explorer.models[0].route, "quick",
        "the draft of the other role was not written"
    );
    window
        .get_by_role_and_label(Role::Button, "Explorer")
        .click();
    window.run_steps(2);
    click(&mut window, "Save role");
    until(&mut window, |w| shows(w, "Explorer saved")).await;
    settled(&mut window).await;
    let config = written(&root);
    assert_eq!(config.agents.explorer.models[0].route, "steady");
    assert_eq!(
        config.agents.worker.categories["wide"].models[0].route, "steady",
        "saving the Explorer kept the Worker's saved category"
    );

    // The refused deletion is tried again once nothing names the route.
    click(&mut window, "Routing");
    until(&mut window, |w| shows(w, "Route quick")).await;
    if window.query_by_label("Delete route quick").is_none() {
        click(&mut window, "Route quick");
    }
    click(&mut window, "Delete route quick");
    click(&mut window, "Delete route");
    until(&mut window, |w| shows(w, "Route 'quick' deleted")).await;
    settled(&mut window).await;
    assert!(!written(&root).routing.routes.contains_key("quick"));
    assert!(written(&root).routing.routes.contains_key("steady"));

    // A profile is copied from the saved one, shown once its view is in, and deleted again;
    // the profile it was copied from does not change.
    let before = file(&root);
    click(&mut window, "Profile menu");
    window
        .get_by_role_and_label(Role::TextInput, "New profile name")
        .focus();
    window.run_steps(2);
    window
        .get_by_role_and_label(Role::TextInput, "New profile name")
        .type_text("night");
    window.run_steps(2);
    click(&mut window, "New profile");
    until(&mut window, |w| shows(w, "Role profile 'night' created")).await;
    settled(&mut window).await;
    let created = file(&root);
    assert!(created.contains("role_profiles.night"), "{created}");
    assert!(
        created.starts_with(before.trim_end_matches('\n')),
        "the profile it was copied from is unchanged: {created}"
    );
    // The created profile is shown; a route saved in it is not the default profile's, and the
    // profile control switches between the two.
    click(&mut window, "Add route");
    window
        .get_by_role_and_label(Role::TextInput, "Logical model name")
        .focus();
    window.run_steps(2);
    window
        .get_by_role_and_label(Role::TextInput, "Logical model name")
        .type_text("nightly");
    window.run_steps(2);
    click(&mut window, "Accept name");
    click(&mut window, "Save routing");
    until(&mut window, |w| shows(w, "Route 'nightly' saved")).await;
    settled(&mut window).await;
    assert!(
        !written(&root).routing.routes.contains_key("nightly"),
        "the route went to the profile, not to the default routes"
    );
    choose(&mut window, "Role profile", "default");
    until(&mut window, |w| {
        !shows(w, "Route nightly")
            && w.query_by_label("Profile menu")
                .is_some_and(|menu| !menu.accesskit_node().is_disabled())
    })
    .await;
    choose(&mut window, "Role profile", "night");
    until(&mut window, |w| shows(w, "Route nightly")).await;
    quiet(&mut window).await;
    // An edit of the profile switched to: its route is deleted again.
    if window.query_by_label("Delete route nightly").is_none() {
        click(&mut window, "Route nightly");
    }
    click(&mut window, "Delete route nightly");
    click(&mut window, "Delete route");
    until(&mut window, |w| shows(w, "Route 'nightly' deleted")).await;
    settled(&mut window).await;
    assert!(!file(&root).contains("nightly"), "{}", file(&root));
    click(&mut window, "Profile menu");
    click(&mut window, "Delete profile");
    until(&mut window, |w| shows(w, "Role profile 'night' deleted")).await;
    settled(&mut window).await;
    assert_eq!(file(&root), before, "deleting the copy restores the file");

    actions.send(Action::Shutdown).await.unwrap();
    desktop.await.unwrap();
    let _ = stop.send(true);
    serving.abort();
}
