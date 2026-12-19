//! Whether a profile hands its request slots out in arrival order follows the configuration the
//! core applied, and only that: a reload that fails after it replaced some project's model
//! changes neither the mode nor the limit, and the one that succeeds changes both.
//!
//! The core is booted through the production composition (the startup project's model is the
//! test seam). Two other projects compose their own models from the files on disk, and the
//! reload replaces them in the order they were composed; the second one's file is broken.
use super::*;

const SUBSCRIPTION: &str = "claude";

/// A user configuration with a plain profile `fixture` (what the runs use) and the profile
/// `claude`, which is SDK-capable (subscription over Anthropic Messages, one slot) or not (an
/// API-key profile with two slots).
fn config_text(base_url: &str, sdk_capable: bool) -> String {
    let claude = if sdk_capable {
        "type = 'anthropic-subscription'\n\
         credential = { type = 'keyring', service = 'evorch', account = 'claude' }\n\
         max_concurrent_requests = 1\n"
            .to_owned()
    } else {
        format!(
            "type = 'anthropic'\n\
             api_key_env = '{KEY_VARIABLE}'\n\
             max_concurrent_requests = 2\n"
        )
    };
    format!(
        "version = {}\n\
         [providers.fixture]\n\
         type = 'neuralwatt'\n\
         base_url = '{base_url}'\n\
         api_key_env = '{KEY_VARIABLE}'\n\
         models = ['{model}']\n\
         default_model = '{model}'\n\
         [providers.{SUBSCRIPTION}]\n\
         base_url = 'https://api.anthropic.com/v1'\n\
         models = ['{model}']\n\
         default_model = '{model}'\n\
         {claude}\
         [routing.routes]\n\
         worker = [{{ profile = 'fixture' }}]\n",
        config::CURRENT_VERSION,
        model = cache::MODEL,
    )
}

fn start_chat(core: &BootstrappedHost, project: &str, thread: &str, number: u8) -> runtime::RunId {
    let send = SendChat {
        project: ProjectId::new(project).unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(format!("00000000-0000-4000-8000-00000000002{number}"))
            .unwrap(),
        composer_role: ComposerRole::Worker,
        text: cache::GOAL.into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    };
    let mut host = core.host.lock().unwrap();
    host.reserve_new_chat_thread(&send).unwrap();
    host.handle_command(
        Command::Conversation(workbench_protocol::namespaces::ConversationCommand::SendChat(send)),
        local_desktop(),
    )
    .unwrap()
    .run_id
    .unwrap()
    .as_str()
    .parse()
    .unwrap()
}

async fn reload(core: &BootstrappedHost, name: &str) -> OperationState {
    let id = OperationId::new(name).unwrap();
    settle(
        core,
        &id,
        SettingsCommand::ReloadModels(ReloadModels {
            operation_id: id.clone(),
        }),
    )
    .await
}

// Given: profile `claude` is SDK-capable with one slot (held by the test), and two other
//        projects P1 and P2 have each composed their model by running a turn
// When: the user configuration is changed to a profile that is not SDK-capable with two
//       slots, and P2's own configuration file is broken; the models are reloaded
// Then: the reload fails after P1's model was replaced, and the mode, the limit and the count
//       are all unchanged; once only P2's file is repaired the reload succeeds and the mode,
//       the limit and the count follow the new configuration
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_reload_that_fails_after_a_replacement_changes_neither_the_mode_nor_the_limit() {
    unsafe { std::env::set_var(KEY_VARIABLE, "fixture-key") };
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let url = provider.profile().base_url;
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let mut roots = Vec::new();
    for name in ["p1", "p2"] {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        roots.push(dir.canonicalize().unwrap());
    }
    std::fs::write(user.join("config.toml"), config_text(&url, true)).unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "startup", &root)
        .unwrap();
    for (id, root) in [("q1", &roots[0]), ("q2", &roots[1])] {
        document
            .sidebar
            .add_project(StateProject::new(id), id, root)
            .unwrap();
    }
    for (thread, project) in [("t1", "q1"), ("t2", "q2")] {
        document.sidebar.threads.push(ThreadRecord::new(
            StateThread::new(thread),
            StateProject::new(project),
            thread,
        ));
    }
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut harness = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    let capacity = core
        .runtime
        .provider_capacity()
        .expect("the core owns a registry");
    assert!(capacity.serves_in_order(SUBSCRIPTION));
    assert!(!capacity.serves_in_order("fixture"));
    let held = capacity
        .try_acquire(SUBSCRIPTION)
        .expect("the one slot is free");

    let mut runs = Vec::new();
    for (project, thread, number) in [("q1", "t1", 1), ("q2", "t2", 2)] {
        provider.enqueue(vec![cache::answer()]);
        let run = start_chat(&core, project, thread, number);
        cache::through(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
        runs.push(run);
    }
    assert_eq!(
        provider.requests().len(),
        2,
        "each project composed its own model and answered through it"
    );

    std::fs::write(user.join("config.toml"), config_text(&url, false)).unwrap();
    let broken = config::project_main_config_path(&roots[1]);
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, "role_profile = [\n").unwrap();
    assert!(matches!(
        reload(&core, "reload-broken").await,
        OperationState::Failed { .. }
    ));
    assert!(
        capacity.serves_in_order(SUBSCRIPTION),
        "a reload that failed applies nothing"
    );
    assert!(
        capacity.try_acquire(SUBSCRIPTION).is_none(),
        "the limit is still one"
    );
    assert_eq!(capacity.in_use(SUBSCRIPTION), 1);

    std::fs::remove_file(&broken).unwrap();
    assert_eq!(
        reload(&core, "reload-repaired").await,
        OperationState::Ready
    );
    assert!(
        !capacity.serves_in_order(SUBSCRIPTION),
        "the applied configuration is not SDK-capable"
    );
    let second = capacity
        .try_acquire(SUBSCRIPTION)
        .expect("the limit is two now");
    assert_eq!(
        capacity.in_use(SUBSCRIPTION),
        2,
        "the held slot was carried over"
    );
    drop((held, second));
    assert_eq!(capacity.in_use(SUBSCRIPTION), 0);
    provider.assert_drained();
    for run in runs {
        core.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        core.runtime.wait(run).await.unwrap();
    }
    core.shutdown().await.unwrap();
}
