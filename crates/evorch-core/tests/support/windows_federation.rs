//! Run the shared peer protocol checks with the installed Windows Core and CLI.
use super::federation_stdio as stdio;
use core_instance::ConfigIdentity;
use std::path::Path;
use tokio::process::Command;

pub async fn check(root: &Path) {
    // Keep configuration discovery independent of the project the smoke test opens.
    let cwd = root.join("federation cwd");
    std::fs::create_dir(&cwd).unwrap();
    let installed = |name: &str| {
        let mut cmd = Command::new(root.join("bin").join(name));
        cmd.current_dir(&cwd).kill_on_drop(true);
        cmd
    };
    for enabled in [true, false] {
        let config = root.join(format!("federation-{enabled}"));
        let identity = ConfigIdentity::new(&config).unwrap();
        stdio::configure(identity.config_dir(), enabled);
        let core = |args: &[&str]| {
            let mut cmd = installed("evorch-core.exe");
            cmd.args(args).arg("--config-dir").arg(&config);
            cmd
        };
        let mut server = stdio::start(core(&[])).await;
        let relay = || core(&["connect-stdio"]);
        let rotate = || core(&["federation", "rotate-instance"]);
        let live = if enabled {
            let peer = stdio::Peer::connect(relay(), true).await.unwrap();
            let id = stdio::bounded(stdio::accepted(&peer.client)).await;
            stdio::rotation(rotate(), None).await;
            Some((peer, id))
        } else {
            stdio::disabled(relay).await;
            None
        };
        let stop = stdio::bounded(
            installed("evorch.exe")
                .args(["core", "stop", "--yes", "--user-config"])
                .arg(&config)
                .output(),
        )
        .await
        .unwrap();
        assert!(
            stop.status.success()
                && String::from_utf8_lossy(&stop.stdout)
                    .lines()
                    .any(|line| line.starts_with("Seal confirmed ")),
            "{stop:?}"
        );
        assert!(stdio::reap(&mut server).await.success());
        if let Some((peer, id)) = live {
            peer.expect_exit().await;
            stdio::rotation(rotate(), Some(&id)).await;
        }
    }
}
