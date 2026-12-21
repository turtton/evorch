//! `sandbox.auto_review_prompt` is judged at core start and after each shared configuration
//! reload, and nowhere else.

use super::initial_routing_tests::{boot, operation};
use super::*;
use event_bus::{EventKind, event::diagnostic_codes};
use workbench_protocol::{ids::OperationId, namespaces::settings::*, operation::OperationState};

const GUIDANCE: &str = "Prefer to ask before pushing.";

fn prompt_file(text: &str) -> String {
    format!("version = 3\n[sandbox]\nauto_review_prompt = '''{text}'''\n")
}

struct Layout {
    _dir: test_socket_dir::SplitDir,
    options: BootstrapOptions,
}

impl Layout {
    fn new(config_in_project: bool) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config_dir = if config_in_project {
            project.join("cfg")
        } else {
            dir.path().join("config")
        };
        #[cfg(unix)]
        std::fs::create_dir(&config_dir).unwrap();
        #[cfg(windows)]
        windows_security::create_private(&config_dir).unwrap();
        let config_dir = config_dir.canonicalize().unwrap();
        // Match core-instance's local Win32 spelling for SQLite. Its VFS
        // classifies a verbatim drive path as UNC during WAL checkpoints.
        #[cfg(windows)]
        let config_dir = windows_security::installation::Directory::pin(&config_dir)
            .unwrap()
            .dos_path()
            .unwrap()
            .to_owned();
        let options = BootstrapOptions {
            project_root: project.canonicalize().unwrap(),
            config_dir,
            ownership_root: dir.sockets().into(),
        };
        Self { _dir: dir, options }
    }

    fn write(&self, text: &str) {
        // The simulated editor runs alongside the live Core's trusted reads.
        #[cfg(windows)]
        let _write = config::save::main_file_write_guard();
        std::fs::write(self.options.config_dir.join("config.toml"), text).unwrap();
    }
}

async fn reload(core: &BootstrappedHost, id: &str) -> OperationState {
    let id = OperationId::new(id).unwrap();
    let settings = {
        let mut host = core.host.lock().unwrap();
        host.handle_command(
            workbench_protocol::commands::Command::Settings(SettingsCommand::ReloadModels(
                ReloadModels {
                    operation_id: id.clone(),
                },
            )),
            crate::provenance::local_desktop(),
        )
        .unwrap();
        host.areas.settings.clone()
    };
    settings.wait_operation(&id).await.unwrap().operation.state
}

#[tokio::test]
async fn startup_applies_the_guidance_of_the_main_file() {
    let layout = Layout::new(false);
    layout.write(&prompt_file(GUIDANCE));
    let mut core = boot(&layout.options).await;
    assert_eq!(core.runtime.auto_review_prompt().as_deref(), Some(GUIDANCE));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_does_not_apply_a_file_inside_the_project() {
    let layout = Layout::new(true);
    layout.write(&prompt_file(GUIDANCE));
    let mut core = boot(&layout.options).await;
    assert_eq!(core.runtime.auto_review_prompt(), None);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reload_follows_the_file_and_a_failed_one_keeps_what_was_in_effect() {
    let layout = Layout::new(false);
    layout.write("version = 3\n");
    let mut core = boot(&layout.options).await;
    assert_eq!(core.runtime.auto_review_prompt(), None);
    let mut events = core.runtime.event_bus().subscribe();

    // An edit followed by a reload puts the new text in effect.
    layout.write(&prompt_file(GUIDANCE));
    operation(
        &core,
        SettingsCommand::RefreshSettings(RefreshSettings {
            operation_id: OperationId::new("refresh-1").unwrap(),
        }),
    )
    .await;
    operation(
        &core,
        SettingsCommand::ReloadModels(ReloadModels {
            operation_id: OperationId::new("reload-1").unwrap(),
        }),
    )
    .await;
    assert_eq!(core.runtime.auto_review_prompt().as_deref(), Some(GUIDANCE));

    // A file that no longer parses fails the reload and leaves the guidance as it was.
    layout.write("version = 3\n[sandbox\nauto_review_prompt = 'x'\n");
    assert_ne!(reload(&core, "reload-broken").await, OperationState::Ready);
    assert_eq!(core.runtime.auto_review_prompt().as_deref(), Some(GUIDANCE));

    // Removing the key, then a value over the limit, each end the old guidance; only the
    // second says why.
    layout.write(&prompt_file(GUIDANCE));
    assert_eq!(reload(&core, "reload-again").await, OperationState::Ready);
    layout.write("version = 3\n");
    assert_eq!(reload(&core, "reload-removed").await, OperationState::Ready);
    assert_eq!(core.runtime.auto_review_prompt(), None);
    assert!(not_applied(&mut events).is_empty());

    layout.write(&prompt_file(GUIDANCE));
    assert_eq!(reload(&core, "reload-set").await, OperationState::Ready);
    assert_eq!(core.runtime.auto_review_prompt().as_deref(), Some(GUIDANCE));
    let too_long = "a".repeat(4097);
    layout.write(&prompt_file(&too_long));
    assert_eq!(reload(&core, "reload-long").await, OperationState::Ready);
    assert_eq!(core.runtime.auto_review_prompt(), None);
    let diagnostics = not_applied(&mut events);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(!diagnostics[0].contains(&too_long));
    core.shutdown().await.unwrap();
}

fn not_applied(events: &mut event_bus::EventReceiver) -> Vec<String> {
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code == diagnostic_codes::AUTO_REVIEW_PROMPT_NOT_APPLIED =>
            {
                Some(diagnostic.detail)
            }
            _ => None,
        })
        .collect()
}
