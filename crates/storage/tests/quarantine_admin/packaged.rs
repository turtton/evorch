//! Run after packaging, with the actual CLI and Core from one trusted build.
//! Only the synthetic database is created through test-support APIs.
use super::fixture::{Fixture, MANIFEST};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use storage::{
    admin_audit::{AuditOperation, AuditOutcome, AuditState, AuditSurface},
    recovery::quarantine::QuarantineCompletion,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

#[path = "packaged/agent.rs"]
mod agent;

struct Desktop<'a> {
    bin: &'a Path,
    root: &'a Path,
    config: &'a Path,
}
impl Desktop<'_> {
    fn command(&self, name: &str) -> Command {
        let mut exe = self.bin.join(name);
        if cfg!(windows) {
            exe.set_extension("exe");
        }
        let mut command = Command::new(exe);
        command
            .kill_on_drop(true)
            .env_clear()
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .current_dir(self.root.join("project"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        #[cfg(windows)]
        {
            let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
            command
                .env("SystemRoot", &windows)
                .env("windir", &windows)
                .env("PATH", windows.join("System32"))
                .env("ComSpec", windows.join(r"System32\cmd.exe"))
                .env("LOCALAPPDATA", self.root.join("data"))
                .env("APPDATA", self.root.join("data"));
            for key in ["TEMP", "TMP"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        #[cfg(unix)]
        {
            command
                .env("PATH", "/usr/bin:/bin")
                .env("XDG_CONFIG_HOME", self.root.join("data"))
                .env("XDG_STATE_HOME", self.root.join("data"));
            if let Some(bundle) = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE") {
                command.env("EVORCH_PROCESS_GUARD_BUNDLE", bundle);
            }
        }
        command
    }

    async fn cli(&self, args: &[&str], success: bool) -> String {
        let result = timeout(
            Duration::from_secs(25),
            self.command("evorch")
                .arg("core")
                .args(args)
                .arg("--user-config")
                .arg(self.config)
                .output(),
        )
        .await
        .expect("CLI timeout")
        .unwrap();
        let text = format!(
            "{}\n{}",
            String::from_utf8(result.stdout).unwrap(),
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            result.status.code(),
            Some(if success { 0 } else { 1 }),
            "{args:?}: {text}"
        );
        text
    }

    async fn start(&self, mut command: Command) -> tokio::process::Child {
        let mut core = command
            .arg("--config-dir")
            .arg(self.config)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(core.stdout.take().unwrap());
        let mut line = String::new();
        timeout(Duration::from_secs(45), stdout.read_line(&mut line))
            .await
            .expect("Core readiness")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).expect("Core readiness JSON")["status"],
            "ready"
        );
        core
    }

    async fn exercise(&self, discard: bool) -> Option<String> {
        let core = self.start(self.command("evorch-core")).await;
        let list = self.cli(&["quarantine", "list"], true).await;
        assert!(list.contains("1 quarantined graph(s)"), "{list}");
        let id = list
            .lines()
            .find(|row| row.contains(" (revision "))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        let show = self.cli(&["quarantine", "show", id], true).await;
        assert!(
            show.contains("2 member(s)") && show.contains("reason cold_boot"),
            "{show}"
        );
        let op = if discard {
            let view = self.cli(&["graphs", "show", id], true).await;
            assert!(
                view.contains("resume: blocked") && view.contains("release: blocked"),
                "{view}"
            );
            for action in ["resume", "release"] {
                let refused = self.cli(&["graphs", action, id, "--yes"], false).await;
                assert!(refused.contains(&format!("{action}: blocked")), "{refused}");
            }
            let refused = self.cli(&["quarantine", "discard", id], false).await;
            assert!(refused.contains("nothing was sent"), "{refused}");
            assert_eq!(show, self.cli(&["quarantine", "show", id], true).await);
            let receipt = self
                .cli(&["quarantine", "discard", id, "--yes"], true)
                .await;
            let id = receipt
                .lines()
                .find_map(|row| {
                    row.strip_prefix("operation ")?
                        .strip_suffix(": completed, outcome succeeded")
                })
                .unwrap_or_else(|| panic!("{receipt}"));
            Some(id.to_owned())
        } else {
            None
        };
        let after = self.cli(&["quarantine", "show", id], true).await;
        assert!(after.contains("discard complete"), "{after}");
        self.stop(core).await;
        op
    }

    async fn stop(&self, mut core: tokio::process::Child) {
        let stop = self.cli(&["stop", "--yes"], true).await;
        assert!(
            stop.lines().any(|line| line.starts_with("Seal confirmed ")),
            "{stop}"
        );
        let status = timeout(Duration::from_secs(30), core.wait())
            .await
            .expect("Core shutdown")
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

fn install() -> (PathBuf, tempfile::TempDir, PathBuf) {
    let bin = PathBuf::from(std::env::var_os("EVORCH_TEST_DESKTOP").expect("packaged install"));
    assert!(bin.is_absolute());
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    #[cfg(windows)]
    windows_security::create_private(&config).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&config)
            .unwrap();
    }
    for name in ["project", "data", "cache"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    (bin, dir, config)
}

#[tokio::test]
#[ignore = "requires a packaged CLI and Core in EVORCH_TEST_DESKTOP"]
async fn packaged_core_discards_once_and_preserves_the_cli_receipt_across_cold_boot() {
    let (bin, dir, config) = install();
    let mut fixture = Fixture::at(dir, config.join("evorch-events.db"));
    fixture.seed_quarantine(false, false);
    let before = fixture.graph();
    assert!(!before.revoked);
    assert_eq!((fixture.control_rows(), fixture.effect_rows()), (0, 0));
    drop(fixture.storage.take());
    let desktop = Desktop {
        bin: &bin,
        root: fixture._dir.path(),
        config: &config,
    };
    let op = desktop.exercise(true).await.unwrap();
    assert!(desktop.exercise(false).await.is_none());
    // Reopen only after the two real processes have both exited.
    fixture.reload();
    let after = fixture.graph();
    assert!(after.revoked && after.revision > before.revision);
    assert_eq!(after.completion, QuarantineCompletion::Complete);
    assert_eq!((fixture.control_rows(), fixture.effect_rows()), (1, 1));
    let db = fixture.db();
    let control = db.recovery_graph_control(MANIFEST).unwrap().unwrap();
    assert_eq!(control.effect.operation_id, op);
    let record = db.admin_audit_record(&op).unwrap().unwrap();
    assert_eq!(record.state, AuditState::Finished);
    assert_eq!(record.outcome, Some(AuditOutcome::Succeeded));
    assert_eq!(record.accepted.operation, AuditOperation::Discard);
    assert_eq!(record.accepted.surface, AuditSurface::Cli);
    assert_eq!(record.accepted.key.operation_id, op);
    // Q1 links the audit and effect by operation ID. Its storage write
    // generates a separate attempt nonce, shared with the control record.
    assert_eq!(db.recovery_graph_effect(&op).unwrap(), Some(control));
    let method = if cfg!(windows) {
        "windows-pipe-sid"
    } else {
        "unix-peer-uid"
    };
    assert_eq!(record.accepted.principal.method, method);
    assert!(!record.accepted.principal.subject.is_empty());
    let count: i64 = fixture
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM accepted_admin_operations WHERE operation = 'discard'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    eprintln!(
        "Packaged CLI and Core retained a single discard and its verified {method} receipt across cold boot"
    );
}
