//! Real host, wire subscription, shared desktop actor and egui footer. The
//! fetch seam is the only substitute: no quota endpoint or credential is used.
use async_trait::async_trait;
use egui_kittest::{Harness, kittest::Queryable};
use gui::core_client::{
    Shared,
    connection::{Action, serve},
    enqueue,
    features::{
        FeatureAction, FeatureId, FeatureRequest, FeatureView, Selection,
        diagnostics::quota::{footer, provider_quota_table},
    },
};
use std::sync::{Arc, Mutex};
use workbench_host::{
    areas::diagnostics::quota::test_support::{Fetched, QuotaBasis, with_fetch},
    bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams},
};
use workbench_protocol::{
    commands::Command,
    ids::OperationId,
    namespaces::{
        diagnostics::*,
        settings::{RefreshSettings, ReloadModels, SettingsCommand},
    },
};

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
        unreachable!("quota never calls a model")
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "unused".into()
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
    // Conditions must observe what this frame drew, not a later actor update.
    rendered: Vec<ProviderQuota>,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
}
fn draw(ui: &mut egui::Ui, screen: &mut Screen) {
    let mut shared = screen.shared.lock().unwrap();
    let Shared {
        features,
        cache,
        capabilities,
        connected,
        ..
    } = &mut *shared;
    // Panels come before the central area; conditions read what this frame drew.
    screen.rendered = features.diagnostics().unwrap().quotas.profiles().to_vec();
    egui::Panel::bottom("e2e-quota")
        .resizable(false)
        .show(ui, |ui| {
            footer(ui, &screen.rendered);
            provider_quota_table(ui, &screen.rendered);
        });
    let frame = features.render(
        ui,
        FeatureView {
            reads_held: false,
            connected: *connected,
            capabilities,
            cache,
            selection: &Selection::default(),
        },
    );
    for action in frame.actions {
        enqueue(&screen.actions, &mut shared, Action::Feature(action));
    }
}
type Window = Harness<'static, Screen>;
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
fn profiles(window: &Window) -> Vec<ProviderQuota> {
    window.state().rendered.clone()
}
async fn refresh(actions: &tokio::sync::mpsc::Sender<Action>, tag: u64, id: &str) {
    actions
        .send(Action::Feature(FeatureAction {
            feature: FeatureId::Settings,
            tag,
            request: FeatureRequest::Command(Command::Settings(SettingsCommand::RefreshSettings(
                RefreshSettings {
                    operation_id: OperationId::new(id).unwrap(),
                },
            ))),
        }))
        .await
        .unwrap();
}
/// Replaces the config in one step, so the host never reads a half-written file as a changed
/// profile.
fn write_config(root: &std::path::Path, text: impl AsRef<[u8]>) {
    let scratch = root.join("config.toml.next");
    std::fs::write(&scratch, text).unwrap();
    std::fs::rename(scratch, root.join("config.toml")).unwrap();
}

const CONFIG: &str = r#"version = 3
[providers.work]
provider_type = "openai-codex"
base_url = "https://unused.invalid"
credential = { type = "keyring", service = "evorch", account = "never-read" }
"#;

type Call = (
    String,
    tokio::sync::oneshot::Sender<Result<Vec<QuotaWindow>, QuotaIssue>>,
);

/// A real host served over a socket, with the desktop actor and an egui window on it.
struct Rig {
    root: std::path::PathBuf,
    boot: BootstrappedHost,
    window: Window,
    actions: tokio::sync::mpsc::Sender<Action>,
    received: tokio::sync::mpsc::UnboundedReceiver<Call>,
    // Owning the instance keeps the socket published.
    instance: evorch_core::instance::Instance,
    desktop: tokio::task::JoinHandle<()>,
    stop: tokio::sync::watch::Sender<bool>,
    serving: tokio::task::JoinHandle<()>,
    // The directory must outlive the sockets it holds.
    _dir: test_socket_dir::SplitDir,
}

async fn launch(config: &str) -> Rig {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("config.toml"), config).unwrap();
    let (calls, mut received) = tokio::sync::mpsc::unbounded_channel();
    let boot = with_fetch(
        Arc::new(move |profile, _| {
            let calls = calls.clone();
            Box::pin(async move {
                let (answer, result) =
                    tokio::sync::oneshot::channel::<Result<Vec<QuotaWindow>, QuotaIssue>>();
                calls.send((profile, answer)).unwrap();
                result.await.unwrap().map(|windows| {
                    // What an adapter judges: the first window, which is how every test here shapes it.
                    let used_bp = windows
                        .first()
                        .and_then(|window| window.remaining_basis_points)
                        .map(|remaining| 10_000 - remaining);
                    Fetched {
                        windows,
                        basis: QuotaBasis {
                            used_bp,
                            used_unknown: false,
                            balance_cents: None,
                        },
                    }
                })
            })
        }),
        BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: root.clone(),
                project_root: root.clone(),
                ownership_root: dir.sockets().to_path_buf(),
            },
            TestSeams {
                model: Arc::new(Idle),
                sandbox: Arc::new(Unisolated),
            },
        ),
    )
    .await
    .unwrap();
    // Host construction, including subscription profiles, does not fetch: checked before any
    // client exists to ask for the quota.
    if !config.contains("stop_at_quota") {
        assert!(received.try_recv().is_err());
    }
    let identity = core_instance::ConfigIdentity::new(&root.join("config")).unwrap();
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
    let serving = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn(evorch_core::unix::connection(
                stream,
                backend.clone(),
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
    let window: Window = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(1000.0, 700.0))
        .build_ui_state(
            draw,
            Screen {
                rendered: Vec::new(),
                shared,
                actions: actions.clone(),
            },
        );
    Rig {
        root,
        boot,
        window,
        actions,
        received,
        instance,
        desktop,
        stop,
        serving,
        _dir: dir,
    }
}

impl Rig {
    async fn shutdown(mut self) {
        self.actions.send(Action::Shutdown).await.unwrap();
        self.desktop.await.unwrap();
        let _ = self.stop.send(true);
        self.serving.abort();
        let _ = self.serving.await;
        self.boot.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn quota_updates_and_profile_switch_reach_footer_without_manual_reload() {
    let mut rig = launch(CONFIG).await;
    until(&mut rig.window, |w| !profiles(w).is_empty()).await;
    rig.window.get_by_label("Codex · work · loading…");
    let (profile, answer) = rig.received.recv().await.unwrap();
    assert_eq!(profile, "work");
    let second = workbench_client::WorkbenchClient::connect(
        workbench_client::UnixTransport::connect(&rig.instance.socket)
            .await
            .unwrap(),
        workbench_client::ClientConfig::new(
            workbench_protocol::ids::ClientId::new("quota-second").unwrap(),
            workbench_protocol::handshake::BuildInfo {
                name: "quota-test".into(),
                version: "1".into(),
                revision: None,
            },
        ),
    )
    .await
    .unwrap();
    second
        .query(workbench_protocol::queries::Query::Diagnostics(
            DiagnosticsQuery::GetProviderQuotas(GetProviderQuotas {}),
        ))
        .await
        .unwrap();
    assert!(
        rig.received.try_recv().is_err(),
        "second client must not start another fetch"
    );
    drop(second);
    answer
        .send(Ok(vec![QuotaWindow {
            id: "primary".into(),
            label: "5h".into(),
            remaining_basis_points: Some(7500),
            resets_at_ms: None,
            duration_seconds: Some(18000),
            usage_label: None,
        }]))
        .unwrap();
    until(&mut rig.window, |w| {
        profiles(w)
            .first()
            .is_some_and(|q| q.state == QuotaState::Ready)
    })
    .await;
    assert_eq!(
        profiles(&rig.window)[0].windows[0].remaining_basis_points,
        Some(7500)
    );
    rig.window.get_by_label("Codex · work · 75% 5h");
    assert!(rig.received.try_recv().is_err());
    // The existing profile setting controls both display and acquisition.
    write_config(&rig.root, format!("{CONFIG}\nshow_quota = false\n"));
    refresh(&rig.actions, 999, "quota-off").await;
    until(&mut rig.window, |w| profiles(w).is_empty()).await;
    assert!(rig.window.query_by_label_contains("Codex").is_none());
    assert!(rig.received.try_recv().is_err());
    write_config(&rig.root, format!("{CONFIG}\nshow_quota = true\n"));
    refresh(&rig.actions, 1000, "quota-on").await;
    until(&mut rig.window, |w| !profiles(w).is_empty()).await;
    rig.window.get_by_label("Codex · work · loading…");
    let (profile, answer) = rig.received.recv().await.unwrap();
    assert_eq!(profile, "work");
    answer.send(Ok(Vec::new())).unwrap();
    until(&mut rig.window, |w| {
        profiles(w)[0].state == QuotaState::Ready
    })
    .await;
    rig.shutdown().await;
}

const GATEWAYS: &str = r#"version = 3
[providers.go]
type = "opencode-go"
api_key_env = "EVORCH_E2E_GO_KEY"
[providers.nw]
type = "neuralwatt"
api_key_env = "EVORCH_E2E_NW_KEY"
"#;

fn gateway_windows(profile: &str) -> Vec<QuotaWindow> {
    let window = |id: &str, label: &str, bp: Option<u16>, usage: Option<&str>| QuotaWindow {
        id: id.into(),
        label: label.into(),
        remaining_basis_points: bp,
        resets_at_ms: None,
        duration_seconds: None,
        usage_label: usage.map(str::to_owned),
    };
    match profile {
        "go" => vec![window("rolling", "5h", Some(7000), None)],
        _ => vec![window("balance", "Balance", None, Some("$32.68 remaining"))],
    }
}

async fn answer_next(rig: &mut Rig, expected: &str) {
    let (profile, answer) = rig.received.recv().await.unwrap();
    assert_eq!(profile, expected);
    answer.send(Ok(gateway_windows(&profile))).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn hosted_gateway_quotas_follow_each_profile_switch_in_footer_and_usage() {
    let mut rig = launch(GATEWAYS).await;
    // Both profiles are acquired independently, and nothing needs a Codex profile or history.
    until(&mut rig.window, |w| profiles(w).len() == 2).await;
    let mut asked = vec![
        rig.received.recv().await.unwrap(),
        rig.received.recv().await.unwrap(),
    ];
    asked.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        asked.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        ["go", "nw"]
    );
    for (profile, answer) in asked {
        answer.send(Ok(gateway_windows(&profile))).unwrap();
    }
    until(&mut rig.window, |w| {
        profiles(w).len() == 2 && profiles(w).iter().all(|q| q.state == QuotaState::Ready)
    })
    .await;
    let shown = profiles(&rig.window);
    assert_eq!(
        shown
            .iter()
            .map(|q| (q.profile.as_str(), q.provider))
            .collect::<Vec<_>>(),
        [
            ("go", QuotaProvider::OpencodeGo),
            ("nw", QuotaProvider::Neuralwatt)
        ]
    );
    rig.window.get_by_label("OpenCode Go · go · 70% 5h");
    rig.window
        .get_by_label("Neuralwatt · nw · Balance $32.68 remaining");
    // Usage shows the same snapshot from the same wire.
    rig.window.get_by_label("Provider quota");
    rig.window.get_by_label("70.0%");
    rig.window.get_by_label("$32.68 remaining");

    // Switching one profile off removes it from the footer and Usage, and only it.
    write_config(
        &rig.root,
        GATEWAYS.replace(
            "api_key_env = \"EVORCH_E2E_NW_KEY\"",
            "api_key_env = \"EVORCH_E2E_NW_KEY\"\nshow_quota = false",
        ),
    );
    refresh(&rig.actions, 2000, "nw-off").await;
    until(&mut rig.window, |w| profiles(w).len() == 1).await;
    assert!(rig.window.query_by_label_contains("Neuralwatt").is_none());
    rig.window.get_by_label("OpenCode Go · go · 70% 5h");
    assert!(rig.window.query_by_label("$32.68 remaining").is_none());
    rig.window.get_by_label("70.0%");
    assert!(
        rig.received.try_recv().is_err(),
        "an unchanged profile is not fetched again"
    );

    // Switching it back on fetches it once.
    write_config(&rig.root, GATEWAYS);
    refresh(&rig.actions, 2001, "nw-on").await;
    answer_next(&mut rig, "nw").await;
    until(&mut rig.window, |w| {
        profiles(w).len() == 2 && profiles(w).iter().all(|q| q.state == QuotaState::Ready)
    })
    .await;
    rig.window.get_by_label("$32.68 remaining");
    rig.shutdown().await;
}

fn go_off() -> String {
    GATEWAYS.replace(
        "api_key_env = \"EVORCH_E2E_GO_KEY\"",
        "api_key_env = \"EVORCH_E2E_GO_KEY\"\nshow_quota = false",
    )
}

/// Both gateway profiles asked once and answered, and shown as ready.
async fn both_ready(rig: &mut Rig) {
    until(&mut rig.window, |w| profiles(w).len() == 2).await;
    let mut asked = vec![
        rig.received.recv().await.unwrap(),
        rig.received.recv().await.unwrap(),
    ];
    asked.sort_by(|a, b| a.0.cmp(&b.0));
    for (profile, answer) in asked {
        answer.send(Ok(gateway_windows(&profile))).unwrap();
    }
    until(&mut rig.window, |w| {
        profiles(w).len() == 2 && profiles(w).iter().all(|q| q.state == QuotaState::Ready)
    })
    .await;
}

// Given: both gateway profiles showing their quota
// When: OpenCode Go alone is switched off
// Then: its chip and its Usage rows go and the other profile's stay, with no new fetch
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn switching_opencode_go_off_alone_leaves_neuralwatt_in_footer_and_usage() {
    let mut rig = launch(GATEWAYS).await;
    both_ready(&mut rig).await;
    rig.window.get_by_label("70.0%");

    write_config(&rig.root, go_off());
    refresh(&rig.actions, 3000, "go-off").await;
    until(&mut rig.window, |w| profiles(w).len() == 1).await;
    assert!(rig.window.query_by_label_contains("OpenCode Go").is_none());
    assert!(rig.window.query_by_label("70.0%").is_none());
    rig.window
        .get_by_label("Neuralwatt · nw · Balance $32.68 remaining");
    rig.window.get_by_label("$32.68 remaining");
    assert!(rig.received.try_recv().is_err());
    rig.shutdown().await;
}

// Given: a profile that has been switched off while its fetch was still in flight
// When: the answer to that fetch arrives, and the profile is switched on again
// Then: the old answer is refused (nobody is left to take it), the profile shows as loading
//       in footer and Usage, and only the answer to the new fetch fills it in
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_reply_that_arrives_after_the_profile_went_off_is_never_shown() {
    let mut rig = launch(GATEWAYS).await;
    until(&mut rig.window, |w| profiles(w).len() == 2).await;
    let mut asked = vec![
        rig.received.recv().await.unwrap(),
        rig.received.recv().await.unwrap(),
    ];
    asked.sort_by(|a, b| a.0.cmp(&b.0));
    let (go, mut go_answer) = asked.remove(0);
    let (nw, nw_answer) = asked.remove(0);
    assert_eq!((go.as_str(), nw.as_str()), ("go", "nw"));
    nw_answer.send(Ok(gateway_windows("nw"))).unwrap();
    // Go is still being fetched when it is switched off.
    write_config(&rig.root, go_off());
    refresh(&rig.actions, 3001, "go-off").await;
    until(&mut rig.window, |w| {
        profiles(w).len() == 1 && profiles(w)[0].state == QuotaState::Ready
    })
    .await;
    go_answer.closed().await;
    assert!(
        go_answer.send(Ok(gateway_windows("go"))).is_err(),
        "the fetch of a profile that went off is dropped, not delivered"
    );
    assert!(rig.window.query_by_label_contains("OpenCode Go").is_none());
    assert!(rig.window.query_by_label("70.0%").is_none());

    // Switched on again: a fresh fetch starts from loading, and the dropped one shows nothing.
    write_config(&rig.root, GATEWAYS);
    refresh(&rig.actions, 3002, "go-on").await;
    let (profile, answer) = rig.received.recv().await.unwrap();
    assert_eq!(profile, "go");
    until(&mut rig.window, |w| {
        profiles(w)
            .iter()
            .any(|q| q.profile == "go" && q.state == QuotaState::Loading)
    })
    .await;
    rig.window.get_by_label("OpenCode Go · go · loading…");
    assert!(rig.window.query_by_label("70.0%").is_none());
    answer.send(Ok(gateway_windows("go"))).unwrap();
    until(&mut rig.window, |w| {
        profiles(w)
            .iter()
            .any(|q| q.profile == "go" && q.state == QuotaState::Ready)
    })
    .await;
    rig.window.get_by_label("OpenCode Go · go · 70% 5h");
    rig.window.get_by_label("70.0%");
    rig.shutdown().await;
}

// Given: a gateway profile that showed its quota and whose next fetch fails
// When: the failure is shown
// Then: footer and Usage keep the last value and mark it stale; switching the profile off
//       then removes it from both
#[tokio::test(flavor = "current_thread", start_paused = true)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_failed_refresh_keeps_the_last_gateway_value_marked_stale() {
    let mut rig = launch(GATEWAYS).await;
    both_ready(&mut rig).await;
    // The next period is due; the virtual clock reaches it while everything waits.
    let mut asked = vec![
        rig.received.recv().await.unwrap(),
        rig.received.recv().await.unwrap(),
    ];
    asked.sort_by(|a, b| a.0.cmp(&b.0));
    let (go, go_answer) = asked.remove(0);
    let (nw, nw_answer) = asked.remove(0);
    assert_eq!((go.as_str(), nw.as_str()), ("go", "nw"));
    nw_answer.send(Ok(gateway_windows("nw"))).unwrap();
    go_answer
        .send(Err(QuotaIssue {
            code: QuotaIssueCode::Http,
            http_status: Some(429),
        }))
        .unwrap();
    until(&mut rig.window, |w| {
        profiles(w)
            .iter()
            .any(|q| q.profile == "go" && q.state == QuotaState::Stale)
    })
    .await;
    rig.window.get_by_label("OpenCode Go · go · 70% 5h · stale");
    rig.window.get_by_label("70.0%");
    rig.window.get_by_label_contains("Stale");
    rig.window
        .get_by_label("Neuralwatt · nw · Balance $32.68 remaining");

    write_config(&rig.root, go_off());
    refresh(&rig.actions, 3003, "go-off").await;
    until(&mut rig.window, |w| profiles(w).len() == 1).await;
    assert!(rig.window.query_by_label_contains("OpenCode Go").is_none());
    assert!(rig.window.query_by_label_contains("Stale").is_none());
    rig.shutdown().await;
}

async fn reload(actions: &tokio::sync::mpsc::Sender<Action>, tag: u64, id: &str) {
    actions
        .send(Action::Feature(FeatureAction {
            feature: FeatureId::Settings,
            tag,
            request: FeatureRequest::Command(Command::Settings(SettingsCommand::ReloadModels(
                ReloadModels {
                    operation_id: OperationId::new(id).unwrap(),
                },
            ))),
        }))
        .await
        .unwrap();
}

fn routing_state(window: &Window) -> Option<QuotaRoutingState> {
    profiles(window)
        .first()
        .and_then(|quota| quota.routing.as_ref().map(|routing| routing.state))
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_stop_rule_reaches_the_footer_and_follows_the_applied_configuration() {
    // Given: a profile with a 90% stop rule at startup, which nobody asked the quota of
    let mut rig = launch(&format!("{CONFIG}\nstop_at_quota_used_percent = 90\n")).await;
    let (profile, answer) = rig.received.recv().await.unwrap();
    assert_eq!(profile, "work");

    // When: its reading is 92%
    answer
        .send(Ok(vec![QuotaWindow {
            id: "primary".into(),
            label: "5h".into(),
            remaining_basis_points: Some(800),
            resets_at_ms: None,
            duration_seconds: Some(18000),
            usage_label: None,
        }]))
        .unwrap();

    // Then: the footer marks it stopped and the table says why
    until(&mut rig.window, |w| {
        routing_state(w) == Some(QuotaRoutingState::Stopped)
    })
    .await;
    rig.window.get_by_label("■");
    rig.window.get_by_label("Stopped · 92% ≥ 90%");

    // When: the file says 95% and the models are reloaded, which applies it
    write_config(
        &rig.root,
        format!("{CONFIG}\nstop_at_quota_used_percent = 95\n"),
    );
    refresh(&rig.actions, 4001, "rule-saved").await;
    reload(&rig.actions, 4002, "rule-applied").await;

    // Then: the same reading is open at the applied threshold
    until(&mut rig.window, |w| {
        routing_state(w) == Some(QuotaRoutingState::Open)
    })
    .await;
    assert!(rig.window.query_by_label("■").is_none());
    rig.window.get_by_label("Open");
    rig.shutdown().await;
}
