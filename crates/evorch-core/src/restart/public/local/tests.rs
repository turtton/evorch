use super::*;
use core_launcher::handoff::CurrentElf;

#[tokio::test]
async fn an_update_target_is_not_a_restart_target() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(
        root.join("config.toml"),
        "[core.restart.targets.nix]\nargv = ['/nonexistent-resolver', '{out_link}']\ngui_suffix = 'bin/gui'\ncore_suffix = 'libexec/core'\nresolve_timeout_secs = 60\n\
         [core.restart.targets.pinned]\npath = '/usr/bin/true'\n",
    )
    .unwrap();
    let targets = Arc::new(LocalTargets::new(
        root,
        Arc::new(CurrentElf::record().unwrap()),
        Requirements {
            handoff: 1,
            restart: 1,
            snapshot: 1,
            storage_schema: 1,
            protocol: 1,
            platform: format!("linux-{}", std::env::consts::ARCH),
        },
        ProbeLimits::default(),
    ));
    let epoch = InstanceEpoch(7);
    let listed = targets.targets(epoch).await.unwrap();
    assert_eq!(
        listed
            .targets
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        ["current", "pinned"]
    );
    let binding = RestartBinding {
        target_id: AdminId::new("nix").unwrap(),
        expected_core_epoch: epoch,
        target_revision: listed.revision,
        operation_id: AdminId::new("restart").unwrap(),
        interrupt_on_timeout: false,
    };
    let refused = targets.prepare(&binding).await.err().unwrap();
    assert_eq!(
        refused.details,
        Some(ErrorDetails::RestartRefusal {
            reason: RestartRefusalReason::TargetChanged
        })
    );
}
