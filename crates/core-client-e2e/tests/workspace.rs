//! The sidebar of the desktop client, from a click to the core's sidebar file:
//! two windows, each a real `WorkspaceFeature` drawn by egui and driven through
//! its accessibility tree, share one production core composition over a Unix
//! socket. Rename, pin, archive and trust edits made in one window show up in
//! the other, and both windows converge again after the core is stopped and
//! started over the same files. Every wait observes an explicit state of the
//! shared client or a screen element, never a duration.
use async_trait::async_trait;
use egui::accesskit::Role;
use egui_kittest::{
    Harness, Node,
    kittest::{NodeT, Queryable},
};
use gui::core_client::{
    Shared,
    connection::{Action, serve},
    enqueue,
    features::{FeatureView, Navigation, Selection},
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::{ids::ProjectId, namespaces::workspace::TrustLevel};
use workspace_state::{SidebarDocument, SidebarStore, ThreadId, ThreadRecord, TrustState};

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
        "sidebar-screen".into()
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
    name: &'static str,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    selection: Selection,
}

fn draw(ui: &mut egui::Ui, screen: &mut Screen) {
    let outcome = {
        let mut shared = screen.shared.lock().unwrap();
        let Shared {
            features,
            cache,
            capabilities,
            connected,
            ..
        } = &mut *shared;
        features.render_selector(
            ui,
            FeatureView {
                reads_held: false,
                connected: *connected,
                capabilities,
                cache,
                selection: &screen.selection,
            },
        )
    };
    let mut shared = screen.shared.lock().unwrap();
    for action in outcome.frame.actions {
        enqueue(&screen.actions, &mut shared, Action::Feature(action));
    }
    for navigation in outcome.frame.navigation {
        if let Navigation::SelectProject(project) = navigation {
            screen.selection = Selection {
                project: Some(project),
                thread: None,
            };
        }
    }
}

type Window = Harness<'static, Screen>;

/// The sidebar has the projected rows and project access, with no request
/// outstanding. It does not wait for a detail to show either row.
fn ready(window: &Window) -> bool {
    let shared = window.state().shared.lock().unwrap();
    let feature = shared.features.workspace().unwrap();
    feature.settled()
        && ["t1", "t2"].iter().all(|id| {
            shared
                .cache
                .threads
                .get(*id)
                .is_some_and(|thread| thread.tree.is_some())
        })
        && feature.model().access.len() == 1
}

fn click_nth(window: &mut Window, label: &str, nth: usize) {
    window.get_all_by_label(label).nth(nth).unwrap().click();
    window.run_steps(4);
}

/// Clicks the `nth` element labelled `label` once the sidebar has read what
/// it shows and the element is on the screen.
async fn click(window: &mut Window, label: &str, nth: usize) {
    until(window, |w| {
        ready(w) && w.query_all_by_label(label).nth(nth).is_some()
    })
    .await;
    click_nth(window, label, nth);
}

/// Whether any element's name contains `text` (a title can also name its row).
fn shows(window: &Window, text: &str) -> bool {
    window.query_all_by_label_contains(text).next().is_some()
}

/// The trust of the project as the window last read it; the settings modal shows it.
fn trust(window: &Window) -> Option<TrustLevel> {
    let shared = window.state().shared.lock().unwrap();
    let feature = shared.features.workspace().unwrap();
    feature.model().access.get("p1").map(|access| access.trust)
}

fn pinned(window: &Window, thread: &str) -> bool {
    let shared = window.state().shared.lock().unwrap();
    shared
        .cache
        .threads
        .get(thread)
        .is_some_and(|thread| thread.pinned)
}

async fn until(window: &mut Window, shown: impl Fn(&Window) -> bool) {
    wait_for(window, None, shown).await;
}

async fn wait_for(window: &mut Window, expected: Option<&str>, shown: impl Fn(&Window) -> bool) {
    let changed = window.state().shared.lock().unwrap().changed.clone();
    loop {
        // Register before drawing or checking: the draw itself can send a query,
        // and the core can answer before we get to the await.
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        // A local layout change can need another frame without a core notification.
        window.run();
        if shown(window) {
            return;
        }
        if let Some(expected) = expected {
            let shared = window.state().shared.lock().unwrap();
            let workspace = shared.features.workspace().unwrap();
            let trust = workspace
                .model()
                .access
                .get("p1")
                .map(|access| access.trust);
            eprintln!(
                "WAIT {}: {expected}; awaiting client change \
                 (connected={}, status={:?}, settled={}, p1 trust={trust:?})",
                window.state().name,
                shared.connected,
                shared.status,
                workspace.settled(),
            );
        }
        notification.await;
    }
}

async fn both(a: &mut Window, b: &mut Window, shown: impl Fn(&Window) -> bool + Copy) {
    until(a, shown).await;
    until(b, shown).await;
}

fn settings_button<'w>(window: &'w Window, label: &'w str) -> Option<Node<'w>> {
    window.query_all_by_label(label).find(|node| {
        let node = node.accesskit_node();
        node.role() == Role::Button && !node.is_disabled()
    })
}

async fn activate_settings_button(window: &mut Window, label: &str) {
    eprintln!("STEP {}: activate {label:?}", window.state().name);
    wait_for(window, Some(&format!("enabled {label:?} button")), |w| {
        settings_button(w, label).is_some()
    })
    .await;
    // Address the widget by ID, not by a pointer position that can change
    // between press and release when a settings reply resizes the modal.
    settings_button(window, label).unwrap().click_accesskit();
    // Opening/closing updates the dialog state after drawing it, so render
    // the new state after dispatching the input, without awaiting the core.
    window.step();
    // egui 0.38 asks for one more repaint after the theme settles than 0.36 did.
    window.run_steps(6);
}

async fn set_project_trust(actor: &mut Window, peer: &mut Window, level: TrustLevel) {
    activate_settings_button(actor, "Project settings").await;
    assert!(
        settings_button(actor, "Close").is_some(),
        "{}: Project settings did not open",
        actor.state().name,
    );
    let action = match level {
        TrustLevel::Approved => "Approve project",
        TrustLevel::Unapproved => "Revoke trust",
    };
    activate_settings_button(actor, action).await;
    eprintln!("STEP A+B: wait for p1 trust={level:?}");
    let expected = format!("p1 trust={level:?}");
    for window in [&mut *actor, peer] {
        wait_for(window, Some(&expected), |w| trust(w) == Some(level)).await;
    }
    activate_settings_button(actor, "Close").await;
    assert!(
        settings_button(actor, "Close").is_none(),
        "{}: Project settings did not close",
        actor.state().name,
    );
}

async fn open_core(config: &Path, repo: &Path, owners: &Path) -> BootstrappedHost {
    BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: config.to_path_buf(),
            project_root: repo.to_path_buf(),
            ownership_root: owners.to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap()
}

fn seed(config: &Path, repo: &Path) {
    let titles = [("t1", "first", 2_000), ("t2", "second", 1_000)];
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(workspace_state::ProjectId::new("p1"), "repo", repo)
        .unwrap();
    for (id, title, at) in titles {
        let mut thread = ThreadRecord::new(
            ThreadId::new(id),
            workspace_state::ProjectId::new("p1"),
            title,
        );
        thread.created_at = at;
        thread.updated_at = at;
        document.sidebar.threads.push(thread);
    }
    document.sidebar.refresh_derived();
    let store = SidebarStore::new(config.join("sidebar.json"));
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    drop(lock);
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: config.join("evorch-events.db"),
        ..Default::default()
    })
    .unwrap();
    let upserts: Vec<_> = titles
        .iter()
        .map(|(id, title, at)| storage::threads::ThreadUpsert {
            thread_id: (*id).to_owned(),
            project_id: Some("p1".into()),
            project_root: Some(repo.to_string_lossy().into_owned()),
            title: Some((*title).to_owned()),
            archived: Some(false),
            pinned: Some(false),
            created_at_ns: at * 1_000_000_000,
            updated_at_ns: at * 1_000_000_000,
            ..storage::threads::ThreadUpsert::default()
        })
        .collect();
    storage.handle().upsert_threads_host(&upserts).unwrap();
    storage.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_windows_edit_the_sidebar_through_the_core_and_converge_across_a_core_restart() {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let (config, repo, owners) = (
        root.join("config"),
        root.join("repo"),
        dir.sockets().to_path_buf(),
    );
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let repo = repo.canonicalize().unwrap();
    seed(&config, &repo);
    let mut boot = open_core(&config, &repo, &owners).await;

    let identity = core_instance::ConfigIdentity::new(&root.join("identity")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let backend_for = |boot: &BootstrappedHost| {
        Arc::new(evorch_core::backend::HostBackend::new(
            boot.host.clone(),
            instance.identity.clone(),
        ))
    };
    let current = Arc::new(Mutex::new(Some(backend_for(&boot))));
    let cuts = Arc::new(Mutex::new(Vec::<tokio::sync::watch::Sender<bool>>::new()));
    let connections = Arc::new(Mutex::new(Vec::new()));
    let (accepted, mut acceptances) = tokio::sync::watch::channel(0usize);
    let serving = tokio::spawn({
        let (current, cuts, connections, accepted) = (
            current.clone(),
            cuts.clone(),
            connections.clone(),
            accepted.clone(),
        );
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Some(backend) = current.lock().unwrap().clone() else {
                    continue;
                };
                let (cut, stopped) = tokio::sync::watch::channel(false);
                cuts.lock().unwrap().push(cut);
                accepted.send_modify(|count| *count += 1);
                connections
                    .lock()
                    .unwrap()
                    .push(tokio::spawn(evorch_core::unix::connection(
                        stream, backend, stopped,
                    )));
            }
        }
    });

    let open_window = |name| {
        let launcher = core_launcher::Launcher::with_socket(
            identity.clone(),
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
        let window: Window = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1000.0, 800.0))
            .with_wait_for_pending_images(false)
            .build_ui_state(
                draw,
                Screen {
                    name,
                    shared,
                    actions: actions.clone(),
                    selection: Selection {
                        project: Some(ProjectId::new("p1").unwrap()),
                        thread: None,
                    },
                },
            );
        (window, actions, desktop)
    };
    let (mut a, actions_a, desktop_a) = open_window("A");
    let (mut b, actions_b, desktop_b) = open_window("B");

    eprintln!("STAGE initial");
    both(&mut a, &mut b, |w| {
        ready(w)
            && shows(w, "first")
            && shows(w, "second")
            && trust(w) == Some(TrustLevel::Unapproved)
    })
    .await;
    for window in [&a, &b] {
        assert!(
            window
                .state()
                .shared
                .lock()
                .unwrap()
                .features
                .workspace()
                .unwrap()
                .model()
                .details
                .is_empty()
        );
    }

    eprintln!("STAGE Rename in A");
    // Rename in A from the title's menu: the title the core holds shows in both windows.
    until(&mut a, |w| ready(w) && w.query_by_label("first").is_some()).await;
    a.get_by_label("first").click_secondary();
    a.run_steps(4);
    click(&mut a, "Rename…", 0).await;
    a.get_by_role_and_label(Role::TextInput, "Rename thread")
        .click();
    a.run_steps(4);
    a.get_by_role_and_label(Role::TextInput, "Rename thread")
        .type_text(" v2");
    a.run_steps(4);
    a.key_press(egui::Key::Enter);
    a.run_steps(4);
    both(&mut a, &mut b, |w| shows(w, "first v2")).await;

    eprintln!("STAGE Pin in A");
    // Pin in A: "first v2" is the newest thread, so its row comes first.
    click(&mut a, "☆", 0).await;
    both(&mut a, &mut b, |w| shows(w, "★") && pinned(w, "t1")).await;

    eprintln!("STAGE Trust in A");
    // Trust in A, from the project's settings.
    set_project_trust(&mut a, &mut b, TrustLevel::Approved).await;

    eprintln!("STAGE Unpin in B");
    // Drive B first: a detail reply can queue the unpin for its next frame.
    click(&mut b, "★", 0).await;
    both(&mut b, &mut a, |w| {
        shows(w, "first v2") && !shows(w, "★") && !pinned(w, "t1")
    })
    .await;

    eprintln!("STAGE Trust revoked in B");
    // Trust revoked in B, approved again in A.
    set_project_trust(&mut b, &mut a, TrustLevel::Unapproved).await;
    set_project_trust(&mut a, &mut b, TrustLevel::Approved).await;

    eprintln!("STAGE Archive in A");
    // Archive in A: the thread leaves both windows, the other one stays.
    click(&mut a, "Archive", 0).await;
    both(&mut a, &mut b, |w| {
        !shows(w, "first v2") && shows(w, "second")
    })
    .await;

    eprintln!("STAGE The core stops");
    // The core stops and starts over the same files; both windows are cut and
    // reconnect, and show what the files hold.
    let before = *accepted.borrow();
    let previous_epoch = a
        .state()
        .shared
        .lock()
        .unwrap()
        .cache
        .cursor()
        .unwrap()
        .core_epoch;
    // A real process exit releases every backend reference, not only bootstrap.
    *current.lock().unwrap() = None;
    for cut in cuts.lock().unwrap().drain(..) {
        cut.send(true).unwrap();
    }
    let closing = std::mem::take(&mut *connections.lock().unwrap());
    for connection in closing {
        assert!(connection.await.is_ok());
    }
    boot.shutdown().await.unwrap();
    drop(boot);
    let mut boot = open_core(&config, &repo, &owners).await;
    *current.lock().unwrap() = Some(backend_for(&boot));
    // The windows reconnect when asked to (a user's "reconnect" or the
    // supervisor's retry), not on their own.
    for actions in [&actions_a, &actions_b] {
        actions.send(Action::Reconnect).await.unwrap();
    }
    acceptances
        .wait_for(|count| *count >= before + 2)
        .await
        .unwrap();
    both(&mut a, &mut b, |w| {
        let shared = w.state().shared.lock().unwrap();
        let fresh = shared.connected
            && shared
                .cache
                .cursor()
                .is_some_and(|cursor| cursor.core_epoch != previous_epoch);
        drop(shared);
        fresh
            && ready(w)
            && shows(w, "second")
            && trust(w) == Some(TrustLevel::Approved)
            && !shows(w, "first v2")
    })
    .await;

    eprintln!("STAGE Restore after the restart");
    // The archived conversation is listed under the project's "Archived" section and
    // restored from there.
    click(&mut a, "Archived (1)", 0).await;
    until(&mut a, |w| shows(w, "first v2")).await;
    click(&mut a, "Restore", 0).await;
    // The archived row already shows the title. Keep drawing A until the
    // restore has actually reached the core and returned in the projection.
    both(&mut a, &mut b, |w| {
        shows(w, "first v2")
            && w.state()
                .shared
                .lock()
                .unwrap()
                .cache
                .threads
                .get("t1")
                .is_some_and(|thread| !thread.archived)
    })
    .await;
    let document = SidebarStore::new(config.join("sidebar.json"))
        .read_unlocked()
        .unwrap();
    let states = document.sidebar.resolve_states();
    assert!(!states[&ThreadId::new("t1")].archived);
    assert!(!states[&ThreadId::new("t1")].pinned);
    assert!(!states[&ThreadId::new("t2")].archived);
    assert_eq!(document.sidebar.projects[0].trust, TrustState::Approved);
    let renamed = document
        .sidebar
        .threads
        .iter()
        .find(|t| t.id == ThreadId::new("t1"))
        .unwrap();
    assert_eq!(renamed.title, "first v2");

    for actions in [&actions_a, &actions_b] {
        actions.send(Action::Shutdown).await.unwrap();
    }
    desktop_a.await.unwrap();
    desktop_b.await.unwrap();
    serving.abort();
    boot.shutdown().await.unwrap();
}
