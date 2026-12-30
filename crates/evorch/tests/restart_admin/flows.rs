use super::harness::*;
use evorch::cli::core_admin::AdminCommand;

#[tokio::test]
async fn with_no_core_running_the_cli_exits_1_and_starts_nothing() {
    let env = env();
    for command in [AdminCommand::Status, AdminCommand::Stop { yes: true }] {
        let run = Run::new();
        let code = run
            .drive(&env, command, &NONE, std::future::pending())
            .await;
        assert_eq!(code, 1);
        assert!(
            run.err.text().contains("no evorch core is running"),
            "{}",
            run.err.text()
        );
    }
    assert!(!env.socket.exists());
    let leftovers: Vec<_> = std::fs::read_dir(env.config.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "no lock or launch file: {leftovers:?}"
    );
}
