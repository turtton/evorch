//! The Web access section of the Features screen through the production command path: what a
//! save asks of the running core, what the view says of the core's failures, and how `--web`
//! (forced) changes both.
use crate::common;

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        settings::{
            SettingsArea, SettingsParts,
            feature_options::Unwired,
            web_access::{WebAccessRuntime, WebApplyError, WebRunning},
        },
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

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

/// The core's side as a fake: it follows what it is asked like the real one (`--web` wins over
/// `enabled`, a failure is recorded with the value tried) unless told to refuse.
struct FakeWeb {
    state: Mutex<WebRunning>,
    applied: Mutex<Vec<config::types::WebConfig>>,
    /// The next `apply` fails with this reason (and keeps listening on the port it had).
    refuse: Mutex<Option<String>>,
}

impl FakeWeb {
    fn new(startup: config::types::WebConfig, forced: bool) -> Arc<Self> {
        let applied = config::types::WebConfig {
            enabled: startup.enabled || forced,
            ..startup
        };
        Arc::new(Self {
            state: Mutex::new(WebRunning {
                listening_port: applied.enabled.then_some(applied.port),
                applied,
                failure: None,
                forced,
            }),
            applied: Mutex::default(),
            refuse: Mutex::default(),
        })
    }

    fn calls(&self) -> Vec<config::types::WebConfig> {
        self.applied.lock().unwrap().clone()
    }
}

impl WebAccessRuntime for FakeWeb {
    fn running(&self) -> WebRunning {
        self.state.lock().unwrap().clone()
    }

    fn check_hosts(&self, hosts: &[String]) -> Result<(), String> {
        match hosts.iter().find(|host| host.contains("bad")) {
            Some(host) => Err(host.clone()),
            None => Ok(()),
        }
    }

    fn apply(
        &self,
        target: config::types::WebConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), WebApplyError>> + Send>> {
        self.applied.lock().unwrap().push(target.clone());
        let mut state = self.state.lock().unwrap();
        let wanted = config::types::WebConfig {
            enabled: target.enabled || state.forced,
            ..target
        };
        let result = if wanted == state.applied {
            state.failure = None;
            Ok(())
        } else if let Some(reason) = self.refuse.lock().unwrap().take() {
            state.failure = Some((wanted, reason.clone()));
            Err(WebApplyError {
                reason,
                listening_port: state.listening_port,
            })
        } else {
            state.listening_port = wanted.enabled.then_some(wanted.port);
            state.applied = wanted;
            state.failure = None;
            Ok(())
        };
        Box::pin(async move { result })
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    settings: SettingsArea,
    web: Arc<FakeWeb>,
}

impl Fixture {
    fn new(initial: &str, forced: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), initial).unwrap();
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let source = host.projection().source("settings").unwrap();
        let startup = config::Config::load_strict(&config::LoadOptions {
            user_config_dir: Some(dir.path().to_path_buf()),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        let web = FakeWeb::new(startup.web.clone(), forced);
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(startup),
            reload_models: Arc::new(|| Ok(())),
            tasks: AreaTasks::new(tokio::runtime::Handle::current()),
            source,
            features: Arc::new(Unwired),
            model_fetch: workbench_host::areas::settings::provider_models::ModelFetch::unsupported(
            ),
        });
        let host = host.with_areas(Areas {
            settings: settings.clone(),
            ..Default::default()
        });
        host.set_web_access(web.clone());
        Self {
            dir,
            host,
            settings,
            web,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn query(&self, query: SettingsQuery) -> SettingsReply {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(query),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn view(&self) -> FeatureSettingsView {
        match self.query(SettingsQuery::GetFeatureSettings {}) {
            SettingsReply::FeatureSettings(view) => *view,
            other => panic!("{other:?}"),
        }
    }

    fn revision(&self) -> SettingsRevision {
        self.view().revision
    }

    async fn run(&mut self, id: &str, command: SettingsCommand) -> SettingsOperationView {
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        self.settings.wait_operation(&op(id)).await.unwrap()
    }

    async fn save(&mut self, id: &str, web: WebAccessPatch) -> SettingsOperationView {
        let expected = self.revision();
        self.run(
            id,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: op(id),
                expected_revision: expected,
                changes: FeatureSettingsPatch {
                    web_access: Some(web),
                    ..Default::default()
                },
            }),
        )
        .await
    }

    /// A Config file save of `text` (what the editor does), against the snapshot's revision.
    async fn save_document(&mut self, id: &str, text: &str) {
        let expected = self.settings.snapshot().unwrap().revision;
        let done = self
            .run(
                id,
                SettingsCommand::SaveDocument(SaveDocument {
                    operation_id: op(id),
                    expected_revision: expected,
                    text: text.to_owned(),
                }),
            )
            .await;
        assert_eq!(done.operation.state, OperationState::Ready);
    }

    fn loaded_web(&self) -> config::types::WebConfig {
        config::Config::load_strict(&config::LoadOptions {
            user_config_dir: Some(self.dir.path().to_path_buf()),
            read_env: false,
            ..Default::default()
        })
        .unwrap()
        .web
    }
}

fn enabled(value: bool) -> WebAccessPatch {
    WebAccessPatch {
        enabled: Some(value),
        ..Default::default()
    }
}

fn retry(value: bool) -> WebAccessPatch {
    WebAccessPatch {
        enabled: Some(value),
        retry: true,
        ..Default::default()
    }
}

fn port(value: u16) -> WebAccessPatch {
    WebAccessPatch {
        port: Some(value),
        ..Default::default()
    }
}

const BASE: &str = "version = 3\n[web]\nport = 7000\n";

#[tokio::test]
async fn an_enabled_save_asks_the_core_for_the_verified_web_and_leaves_no_band() {
    let mut f = Fixture::new(BASE, false);

    let done = f.save("on", enabled(true)).await;

    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(done.message, None);
    let calls = f.web.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].enabled && calls[0].port == 7000);
    assert_eq!(calls[0], f.loaded_web());
    let view = f.view();
    assert!(view.restart_pending.is_empty(), "{view:?}");
    let status = view.web_access.unwrap();
    assert_eq!(status.listening_port, Some(7000));
    assert_eq!(status.failure, None);
    assert!(!status.forced);
    // Only the keys named are written; the port and the comments stay.
    assert!(f.file().contains("port = 7000"), "{}", f.file());
}

#[tokio::test]
async fn a_web_that_changed_between_the_write_and_the_read_back_is_not_applied() {
    let mut f = Fixture::new(BASE, false);
    let dir = f.dir.path().to_path_buf();
    f.settings.after_feature_write(Box::new(move || {
        let path = dir.join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, text.replace("port = 7000", "port = 7001")).unwrap();
    }));

    let done = f.save("on", enabled(true)).await;

    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(
        done.message.as_deref(),
        Some(
            "Saved, but not applied to the running core (Web access: the settings file changed during the save). A core restart applies it."
        )
    );
    assert!(f.web.calls().is_empty());
    assert!(
        f.view()
            .restart_pending
            .contains(&FeatureSection::WebAccess)
    );
}

#[tokio::test]
async fn a_change_outside_web_does_not_stop_the_web_from_being_applied() {
    let mut f = Fixture::new(BASE, false);
    let dir = f.dir.path().to_path_buf();
    f.settings.after_feature_write(Box::new(move || {
        let path = dir.join("config.toml");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("[core]\nidle_grace_secs = 9\n");
        std::fs::write(path, text).unwrap();
    }));

    let done = f.save("on", enabled(true)).await;

    assert_eq!(done.message, None);
    assert_eq!(f.web.calls().len(), 1);
}

#[tokio::test]
async fn a_failure_is_shown_for_the_saved_value_only_and_a_save_of_the_running_value_clears_it() {
    // Given: the core serves port 7000; the save of port 8000 fails.
    let mut f = Fixture::new(&format!("{BASE}enabled = true\n"), false);
    *f.web.refuse.lock().unwrap() = Some("port 8000 is already in use".into());

    let done = f.save("b", port(8000)).await;

    assert_eq!(
        done.message.as_deref(),
        Some("Saved, but Web access stays on 7000: port 8000 is already in use.")
    );
    // Then: the card has the failure and the band does not.
    let view = f.view();
    assert!(view.restart_pending.is_empty(), "{view:?}");
    let status = view.web_access.unwrap();
    assert_eq!(status.listening_port, Some(7000));
    assert_eq!(
        status.failure.as_deref(),
        Some("port 8000 is already in use")
    );

    // When: the file is hand-edited to a third value, the failure is not about it.
    let text = f.file().replace("port = 8000", "port = 9000");
    f.save_document("hand", &text).await;
    let view = f.view();
    assert_eq!(view.web_access.unwrap().failure, None);
    assert!(view.restart_pending.contains(&FeatureSection::WebAccess));

    // When: the running value is saved again, nothing is left over.
    f.save("a", port(7000)).await;
    let view = f.view();
    assert_eq!(view.web_access.unwrap().failure, None);
    assert!(view.restart_pending.is_empty());
}

#[tokio::test]
async fn a_huge_host_list_is_counted_not_carried_and_an_enabled_save_keeps_it() {
    // Given: 1,500 hosts in the file (over the 1,024 the wire carries).
    let hosts: Vec<String> = (0..1500).map(|n| format!("h{n}.example.test")).collect();
    let list = hosts
        .iter()
        .map(|host| format!("\"{host}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut f = Fixture::new(&format!("{BASE}allowed_hosts = [{list}]\n"), false);

    // Then: the view has the count only.
    let view = f.view();
    assert_eq!(view.saved.web_access.allowed_hosts, None);
    assert_eq!(view.saved.web_access.allowed_hosts_count, 1500);
    assert_eq!(view.running.web_access.allowed_hosts, None);
    assert_eq!(view.running.web_access.allowed_hosts_count, 1500);
    view.validate_web_access().unwrap();

    // When: only `enabled` is saved, the list stays as it is.
    let done = f.save("on", enabled(true)).await;
    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(f.loaded_web().allowed_hosts, hosts);

    // A short list is carried on the saved side only.
    f.save(
        "few",
        WebAccessPatch {
            allowed_hosts: Some(vec!["a.example.test".into()]),
            ..Default::default()
        },
    )
    .await;
    let view = f.view();
    assert_eq!(
        view.saved.web_access.allowed_hosts.as_deref(),
        Some(&["a.example.test".to_owned()][..])
    );
    assert_eq!(view.running.web_access.allowed_hosts, None);
    assert_eq!(view.running.web_access.allowed_hosts_count, 1);
}

#[tokio::test]
async fn a_host_that_is_not_a_host_name_is_refused_and_nothing_is_written() {
    let mut f = Fixture::new(BASE, false);
    let before = f.file();

    let done = f
        .save(
            "bad",
            WebAccessPatch {
                allowed_hosts: Some(vec!["ok.example.test".into(), "bad host".into()]),
                ..Default::default()
            },
        )
        .await;

    assert_eq!(
        done.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(
        done.message.as_deref(),
        Some("Allowed host \"bad host\" is not a host name.")
    );
    assert_eq!(f.file(), before);
    assert!(f.web.calls().is_empty());
}

#[tokio::test]
async fn the_sentence_depends_on_whether_it_was_a_retry() {
    let mut f = Fixture::new(&format!("{BASE}enabled = true\n"), false);

    *f.web.refuse.lock().unwrap() = Some("port 8000 is already in use".into());
    let plain = f.save("plain", port(8000)).await;
    assert_eq!(
        plain.message.as_deref(),
        Some("Saved, but Web access stays on 7000: port 8000 is already in use.")
    );

    *f.web.refuse.lock().unwrap() = Some("port 8000 is already in use".into());
    let again = f.save("again", retry(true)).await;
    assert_eq!(
        again.message.as_deref(),
        Some("Web access could not start: port 8000 is already in use.")
    );

    let ok = f.save("ok", retry(true)).await;
    assert_eq!(ok.message.as_deref(), Some("Web access started."));
    assert_eq!(f.view().web_access.unwrap().listening_port, Some(8000));

    // Off: nothing to say; a failure to start from nothing has no port to name.
    let off = f.save("off", enabled(false)).await;
    assert_eq!(off.message, None);
    *f.web.refuse.lock().unwrap() = Some("cannot listen".into());
    let on = f.save("on", enabled(true)).await;
    assert_eq!(
        on.message.as_deref(),
        Some("Saved, but Web access could not start: cannot listen.")
    );
    assert_eq!(f.view().web_access.unwrap().listening_port, None);
}

#[tokio::test]
async fn a_core_started_with_web_stays_on_and_off_is_not_a_reason_for_the_band() {
    // Given: a core forced on, with a file that says off.
    let mut f = Fixture::new(BASE, true);
    let view = f.view();
    let status = view.web_access.unwrap();
    assert!(status.forced && status.listening_port == Some(7000));
    assert!(view.restart_pending.is_empty());

    // When: off is saved.
    let done = f.save("off", enabled(false)).await;

    // Then: it is written, nothing is asked of the core, and the band stays empty.
    assert_eq!(
        done.message.as_deref(),
        Some("Saved. Web access stays on: the core was started with --web.")
    );
    assert!(f.web.calls().is_empty());
    assert!(!f.loaded_web().enabled);
    let view = f.view();
    assert!(view.restart_pending.is_empty(), "{view:?}");
    assert_eq!(view.web_access.unwrap().listening_port, Some(7000));

    // Saving on says nothing.
    let on = f.save("on", enabled(true)).await;
    assert_eq!(on.message, None);
    assert!(f.web.calls().is_empty());
}

#[tokio::test]
async fn under_web_an_enabled_save_never_applies_what_waits_for_a_restart_and_only_a_retry_does() {
    // Given: forced on; Config file saves a new origin that waits for a restart.
    let mut f = Fixture::new(
        &format!("{BASE}allowed_origins = [\"https://a.test\"]\n"),
        true,
    );
    let text = f.file().replace("https://a.test", "https://b.test");
    f.save_document("origins", &text).await;
    let waiting = f.view().restart_pending;
    assert_eq!(waiting, [FeatureSection::WebAccess]);

    // When: off is saved, then the same off again (the text does not change).
    for id in ["off-1", "off-2"] {
        let done = f.save(id, enabled(false)).await;
        assert_eq!(
            done.message.as_deref(),
            Some("Saved. Web access stays on: the core was started with --web.")
        );
        // Then: nothing was applied and the band is what it was.
        assert!(f.web.calls().is_empty(), "{id}");
        assert_eq!(f.view().restart_pending, waiting, "{id}");
    }

    // When: a Retry is sent, the saved values are applied, origins included.
    let done = f.save("retry", retry(false)).await;
    assert_eq!(done.message.as_deref(), Some("Web access started."));
    let calls = f.web.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].allowed_origins, ["https://b.test"]);
    assert!(f.view().restart_pending.is_empty());

    // A save that names the port is an explicit change: it is applied.
    f.save("port", port(7100)).await;
    assert_eq!(f.web.calls().len(), 2);
}
