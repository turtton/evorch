use super::*;
use crate::restart::public::{RestartSettings, UpdateCatalog};
use core_launcher::handoff::CurrentElf;

const UPDATE_AND_PINNED: &str = "[core.restart.targets.nix]\nargv = ['/nonexistent-resolver', '{out_link}']\ngui_suffix = 'bin/gui'\ncore_suffix = 'libexec/core'\nresolve_timeout_secs = 60\n\
     [core.restart.targets.pinned]\npath = '/usr/bin/true'\n";

fn local_targets(settings: Arc<RestartSettings>) -> Arc<LocalTargets> {
    Arc::new(LocalTargets::new(
        settings,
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
    ))
}

fn binding(id: &str, revision: Revision) -> RestartBinding {
    RestartBinding {
        target_id: AdminId::new(id).unwrap(),
        expected_core_epoch: InstanceEpoch(7),
        target_revision: revision,
        operation_id: AdminId::new("restart").unwrap(),
        interrupt_on_timeout: false,
    }
}

fn target_changed() -> Option<ErrorDetails> {
    Some(ErrorDetails::RestartRefusal {
        reason: RestartRefusalReason::TargetChanged,
    })
}

// Given: a planned-restart listing and the Update targets, which read the same settings file
// When: the file is saved with another target and restored, and only the Update targets read it
//       in between
// Then: the listing's binding is stale, as it is when the planned-restart reader saw the change
#[tokio::test]
async fn an_update_read_across_a_save_and_a_restore_makes_a_planned_binding_stale() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let config = root.join("config.toml");
    std::fs::write(&config, UPDATE_AND_PINNED).unwrap();
    let settings = Arc::new(RestartSettings::new(root));
    let planned = local_targets(settings.clone());
    let update = Arc::new(UpdateCatalog::new(
        settings,
        1,
        format!("linux-{}", std::env::consts::ARCH),
        ProbeLimits::default(),
    ));
    let listed = planned.targets(InstanceEpoch(7)).await.unwrap();
    std::fs::write(
        &config,
        format!("{UPDATE_AND_PINNED}[core.restart.targets.saved]\npath = '/usr/bin/false'\n"),
    )
    .unwrap();
    assert!(update.update_targets().await.is_ok());
    std::fs::write(&config, UPDATE_AND_PINNED).unwrap();
    assert!(update.update_targets().await.is_ok());
    let refused = planned
        .prepare(&binding("pinned", listed.revision))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.details, target_changed());
    let relisted = planned.targets(InstanceEpoch(7)).await.unwrap();
    assert_ne!(relisted.revision, listed.revision);
}

#[tokio::test]
async fn an_update_target_is_not_a_restart_target() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("config.toml"), UPDATE_AND_PINNED).unwrap();
    let targets = local_targets(Arc::new(RestartSettings::new(root)));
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
    let binding = binding("nix", listed.revision);
    let refused = targets.prepare(&binding).await.err().unwrap();
    assert_eq!(refused.details, target_changed());
}
