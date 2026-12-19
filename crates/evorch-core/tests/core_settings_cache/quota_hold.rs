//! A run held back by a quota stop picks up a configuration change made while it waits.
//!
//! The stopped profile has a stop rule. Rewriting the profile with another endpoint and reloading
//! the models drops the stop with its old source; the run that waited then prepares and sends
//! on the endpoint in force when it wakes, never on the one it was held for. The core is booted
//! through the production composition (the startup project's model is the test seam); the held
//! run is in the other project, whose model the settings save replaces.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use workbench_host::areas::diagnostics::quota::test_support::{Fetched, QuotaBasis, with_fetch};
use workbench_protocol::namespaces::diagnostics::{
    DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply, GetProviderQuotas, QuotaRoutingState,
};

const BALANCE_THRESHOLD_USD: u32 = 5;

fn config_text(base_url: &str) -> String {
    format!(
        "version = {}\n\
         [providers.fixture]\n\
         type = 'neuralwatt'\n\
         base_url = '{base_url}'\n\
         api_key_env = '{KEY_VARIABLE}'\n\
         models = ['{model}']\n\
         default_model = '{model}'\n\
         stop_below_balance_usd = {BALANCE_THRESHOLD_USD}\n\
         [routing.routes]\n\
         worker = [{{ profile = 'fixture' }}]\n",
        config::CURRENT_VERSION,
        model = cache::MODEL,
    )
}

async fn wait_for_published_stop(core: &BootstrappedHost, waiting: u32) {
    // Subscribe first so a concurrent publication cannot fall between the two.
    let mut notices = core
        .host
        .lock()
        .unwrap()
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let session = SessionId::new("quota-hold-test").unwrap();
    let query = Query::Diagnostics(DiagnosticsQuery::GetProviderQuotas(GetProviderQuotas {}));
    loop {
        let reply = core
            .host
            .lock()
            .unwrap()
            .handle_query(&session, &query, &local_desktop())
            .unwrap();
        let QueryReply::Diagnostics(DiagnosticsReply::ProviderQuotas(quotas)) = reply else {
            panic!("expected provider quotas, got {reply:?}");
        };
        if quotas.profiles.iter().any(|profile| {
            profile.profile == "fixture"
                && profile.routing.as_ref().is_some_and(|routing| {
                    routing.state == QuotaRoutingState::Stopped && routing.waiting == waiting
                })
        }) {
            return;
        }
        loop {
            let event = notices
                .recv()
                .await
                .expect("quota subscription ended")
                .event;
            assert!(!event.ends_subscription(), "{event:?}");
            if matches!(
                event,
                UiEvent::Diagnostics(DiagnosticsEvent::ProviderQuotasChanged {})
            ) {
                break;
            }
        }
    }
}

// Given: a run in project q held back because its only profile is stopped, with the profile's
//        endpoint being the first mock
// When: the file is rewritten with the second mock as the endpoint (the rule kept), which changes
//       nothing until the models are reloaded, and then the models are reloaded
// Then: the run stays held with nothing sent anywhere after the save; the reload ends the stop
//       (its source changed), and the run sends exactly once, to the second endpoint
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_run_held_by_a_quota_stop_sends_to_the_endpoint_saved_while_it_waited() {
    unsafe { std::env::set_var(KEY_VARIABLE, "fixture-key") };
    let project = cache::Project::new();
    let first = cache::Provider::new().await;
    let second = cache::Provider::new().await;
    let first_url = first.profile().base_url;
    let second_url = second.profile().base_url;
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let other = root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other = other.canonicalize().unwrap();
    std::fs::write(user.join("config.toml"), config_text(&first_url)).unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "startup", &root)
        .unwrap();
    document
        .sidebar
        .add_project(StateProject::new("q"), "other", &other)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        StateThread::new("t1"),
        StateProject::new("q"),
        "first",
    ));
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    );
    // Let the production quota supervisor own the verdict. A direct capacity write
    // races with its republish when the first waiter registers. Keep subsequent
    // readings (including the new source's) pending so only the reload lifts the stop.
    let first_read = AtomicBool::new(true);
    let mut core = with_fetch(
        Arc::new(move |profile, _| {
            assert_eq!(profile, "fixture");
            if first_read.swap(false, Ordering::Relaxed) {
                Box::pin(std::future::ready(Ok(Fetched {
                    basis: QuotaBasis {
                        used_bp: None,
                        used_unknown: true,
                        balance_cents: Some(499),
                    },
                    ..Default::default()
                })))
            } else {
                Box::pin(std::future::pending())
            }
        }),
        boot,
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    let capacity = core
        .runtime
        .provider_capacity()
        .expect("the core owns a registry");
    wait_for_published_stop(&core, 0).await;

    first.enqueue(vec![cache::answer()]);
    second.enqueue(vec![cache::answer()]);
    let run: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("q").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000009").unwrap(),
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
            Command::Conversation(
                workbench_protocol::namespaces::ConversationCommand::SendChat(send),
            ),
            local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    };
    let run_id = run.to_string();
    tokio::select! {
        () = wait_for_published_stop(&core, 1) => {}
        _ = cache::through(&mut h.receiver, run, AgentRunPhase::Waiting) => {
            panic!("the run answered before reload");
        }
    }
    assert!(capacity.is_quota_waiting(&run_id));
    assert!(first.requests().is_empty() && second.requests().is_empty());

    std::fs::write(user.join("config.toml"), config_text(&second_url)).unwrap();
    assert!(
        capacity.is_quota_waiting(&run_id),
        "a saved file changes nothing until the models are reloaded"
    );
    assert!(first.requests().is_empty() && second.requests().is_empty());

    let reload = OperationId::new("reload-models").unwrap();
    assert_eq!(
        settle(
            &core,
            &reload,
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: reload.clone(),
            }),
        )
        .await,
        OperationState::Ready
    );
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert!(
        first.requests().is_empty(),
        "nothing went to the endpoint the run was held for"
    );
    assert_eq!(
        second.requests().len(),
        1,
        "one request, to the new endpoint"
    );
    assert!(!capacity.is_quota_waiting(&run_id));
    second.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}
