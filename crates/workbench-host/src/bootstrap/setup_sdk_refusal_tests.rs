//! The Settings assistant is not started on a provider whose Claude Agent SDK backend is not set
//! up: the user is told so, and no thread, binding or run is created for it.
use super::initial_routing_tests::{boot, snapshot};
use super::*;
use workbench_protocol::{
    commands::Command,
    conversation::{ConversationCommand, StartSetup},
    errors::{ErrorCode, RetryAdvice},
    ids::{SubmissionId, ThreadId},
};

#[test]
fn start_setup_on_a_provider_that_is_not_set_up_is_refused_before_a_thread_exists() {
    let dir = tempfile::tempdir().unwrap();
    // The fixture reads no keyring: the child process has no session bus to reach one.
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bootstrap::setup_sdk_refusal_tests::refusal_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/evorch-test-bus",
        )
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated environment by the parent test"]
async fn refusal_fixture() {
    let dir = test_socket_dir::SplitDir::new();
    let project = dir.path().join("project");
    let config_dir = dir.path().join("config");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&config_dir).unwrap();
    let options = BootstrapOptions {
        project_root: project.canonicalize().unwrap(),
        config_dir,
        ownership_root: dir.sockets().into(),
    };
    // A Claude subscription profile that names no backend and gives no launch for the SDK: new
    // runs use the SDK, which is not set up.
    std::fs::write(
        options.config_dir.join("config.toml"),
        r#"version = 3
[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-test"]
default_model = "claude-test"
"#,
    )
    .unwrap();
    let core = boot(&options).await;
    assert!(!core.config.providers.is_empty());
    let start = |submission: &str| {
        let revision = snapshot(&core).revision;
        core.host.lock().unwrap().handle_command(
            Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                summary_ref: None,
                thread: ThreadId::new("setup-thread").unwrap(),
                submission_id: SubmissionId::new(submission).unwrap(),
                expected_revision: revision,
                provider: "claude".into(),
                model: "claude-test".into(),
            })),
            crate::provenance::local_desktop(),
        )
    };
    for submission in ["first", "again"] {
        let refusal = start(submission).unwrap_err();
        assert_eq!(refusal.code, ErrorCode::Conflict);
        assert_eq!(refusal.retry, RetryAdvice::UserActionRequired);
        assert!(
            refusal.message.contains(
                "claude is not set up for the Claude Agent SDK backend (see docs/providers.md)."
            ),
            "{refusal:?}"
        );
        assert!(!refusal.message.contains("native"), "{refusal:?}");
    }
    let sidebar = options.config_dir.join("sidebar.json");
    let created = sidebar.is_file()
        && workspace_state::SidebarStore::new(&sidebar)
            .read_unlocked()
            .unwrap()
            .sidebar
            .threads
            .iter()
            .any(|thread| thread.id == workspace_state::ThreadId::new("setup-thread"));
    assert!(!created, "a refused start creates no thread");
    assert!(
        core.runtime.new_run_setup_problem("claude").is_some(),
        "the same judgement the run's admission makes"
    );
}
