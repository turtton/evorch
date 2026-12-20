use evorch_offline::maintenance::parse_args;

fn parse(args: &[&str]) -> Result<evorch_offline::maintenance::MaintenanceArgs, String> {
    parse_args(args.iter().map(|arg| (*arg).into()))
}

#[test]
fn maintenance_defaults_are_safe_and_apply_is_explicit() {
    let args = parse(&["maintenance", "strip-task-progress-cursor"]).unwrap();
    assert!(!args.strip.apply && !args.strip.no_backup && !args.strip.no_vacuum);
    assert!(
        parse(&["maintenance", "strip-task-progress-cursor", "--apply"])
            .unwrap()
            .strip
            .apply
    );
    assert!(parse(&["maintenance", "preview-task-progress-retention", "--apply"]).is_err());
    assert!(
        parse(&[
            "maintenance",
            "strip-task-progress-cursor",
            "--batch-size",
            "0"
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "maintenance",
            "strip-task-progress-cursor",
            "--batch-size",
            "257"
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "maintenance",
            "strip-task-progress-cursor",
            "--backup",
            "backup.db",
            "--no-backup"
        ])
        .is_err()
    );
}

#[test]
fn compact_events_has_its_own_safety_options_and_the_offline_tool_does_not_know_backfill() {
    use storage::maintenance::DeltaMode;
    let args = parse(&["maintenance", "compact-events"]).unwrap();
    let options = args.compact.unwrap();
    assert!(!options.apply);
    assert_eq!(options.delta_mode, DeltaMode::Preserve);
    assert_eq!(options.provider_retention_days, 90);
    let args = parse(&[
        "maintenance",
        "compact-events",
        "--apply",
        "--delta-mode",
        "delete",
        "--provider-retention-days",
        "0",
        "--backup",
        "saved.db",
        "--batch-rows",
        "17",
        "--sidebar",
        "saved-sidebar.json",
    ])
    .unwrap();
    let options = args.compact.unwrap();
    assert!(options.apply);
    assert_eq!(options.delta_mode, DeltaMode::Delete);
    assert_eq!(options.provider_retention_days, 0);
    assert_eq!(options.batch_rows, 17);
    assert_eq!(options.sidebar, Some("saved-sidebar.json".into()));
    for args in [
        vec!["compact-events", "--no-backup"],
        vec!["compact-events", "--no-vacuum"],
        vec!["compact-events", "--max-rows", "1"],
        vec!["compact-events", "--delta-mode", "unknown"],
        vec!["compact-events", "--provider-retention-days", "-1"],
    ] {
        let full = [vec!["maintenance"], args].concat();
        assert!(parse(&full).is_err(), "{full:?}");
    }
    // The online backfill has a parser of its own and takes only its own options;
    // the offline one no longer knows it.
    assert!(parse(&["maintenance", "backfill-events"]).is_err());
}

#[test]
fn vacuum_is_a_preview_until_apply_and_takes_only_apply_and_backup() {
    let options = parse(&["maintenance", "vacuum"]).unwrap().vacuum.unwrap();
    assert!(!options.apply && options.backup.is_none());
    let options = parse(&["maintenance", "vacuum", "--apply", "--backup", "saved.db"])
        .unwrap()
        .vacuum
        .unwrap();
    assert!(options.apply);
    assert_eq!(options.backup, Some("saved.db".into()));
    for args in [
        vec!["vacuum", "--no-backup"],
        vec!["vacuum", "--batch-rows", "1"],
        vec!["vacuum", "--apply", "--apply"],
        vec!["compact-events", "--vacuum"],
    ] {
        let full = [vec!["maintenance"], args].concat();
        assert!(parse(&full).is_err(), "{full:?}");
    }
}

#[test]
fn cleanup_archive_blockers_previews_by_default_and_apply_needs_plan_and_backup() {
    let cleanup = parse(&["maintenance", "cleanup-archive-blockers"])
        .unwrap()
        .cleanup
        .unwrap();
    assert!(!cleanup.apply && cleanup.plan.is_none() && cleanup.backup.is_none());
    let args = parse(&[
        "maintenance",
        "cleanup-archive-blockers",
        "--config-dir",
        "/c",
        "--db",
        "/c/x.db",
        "--apply",
        "--plan",
        "p.json",
        "--backup",
        "b.db",
    ])
    .unwrap();
    let cleanup = args.cleanup.unwrap();
    assert!(cleanup.apply);
    assert_eq!(cleanup.plan, Some("p.json".into()));
    assert_eq!(cleanup.backup, Some("b.db".into()));
    assert_eq!(cleanup.config_dir, Some("/c".into()));
    for args in [
        // apply needs both the plan and the backup
        vec!["--apply"],
        vec!["--apply", "--plan", "p.json"],
        vec!["--apply", "--backup", "b.db"],
        // a plan or backup without apply is never a preview
        vec!["--plan", "p.json"],
        vec!["--backup", "b.db"],
        // a custom database needs its own config directory
        vec!["--db", "/c/x.db"],
        // no escape hatches, no duplicates
        vec!["--existing-backup", "b.db"],
        vec!["--force"],
        vec!["--no-backup"],
        vec!["--apply", "--apply", "--plan", "p", "--backup", "b"],
        vec!["--config-dir", "/a", "--config-dir", "/b"],
    ] {
        let full = [vec!["maintenance", "cleanup-archive-blockers"], args].concat();
        assert!(parse(&full).is_err(), "{full:?}");
    }
    assert!(parse(&["maintenance", "vacuum", "--plan", "p.json"]).is_err());
    assert!(parse(&["maintenance", "vacuum", "--config-dir", "/c"]).is_err());
}

#[test]
fn convert_bodies_is_a_preview_until_apply_and_takes_only_apply_backup_and_event_batch_rows() {
    let options = parse(&["maintenance", "convert-bodies"])
        .unwrap()
        .convert_bodies
        .unwrap();
    assert!(!options.apply && options.backup.is_none());
    let options = parse(&[
        "maintenance",
        "convert-bodies",
        "--apply",
        "--backup",
        "saved.db",
    ])
    .unwrap()
    .convert_bodies
    .unwrap();
    assert!(options.apply);
    assert_eq!(options.backup, Some("saved.db".into()));
    assert_eq!(options.event_batch_rows, None);
    let options = parse(&["maintenance", "convert-bodies", "--event-batch-rows", "250"])
        .unwrap()
        .convert_bodies
        .unwrap();
    assert_eq!(options.event_batch_rows, Some(250));
    for args in [
        vec!["convert-bodies", "--event-batch-rows", "0"],
        vec!["convert-bodies", "--event-batch-rows", "100001"],
        vec!["backfill-events", "--event-batch-rows", "10"],
        vec!["convert-bodies", "--resume"],
        vec!["convert-bodies", "--no-backup"],
        vec!["convert-bodies", "--batch-rows", "1"],
        vec!["convert-bodies", "--apply", "--apply"],
        vec!["vacuum", "--resume"],
    ] {
        let full = [vec!["maintenance"], args].concat();
        assert!(parse(&full).is_err(), "{full:?}");
    }
}

#[test]
fn convert_bodies_cli_leaves_a_converted_database_alone_and_refuses_a_non_empty_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.db");
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    drop(db);
    std::fs::File::create(dir.path().join("events.db.maintenance-lock")).unwrap();
    let run = |extra: &[&str]| {
        std::process::Command::new(
            std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
        )
        .args([
            "maintenance",
            "convert-bodies",
            "--db",
            path.to_str().unwrap(),
        ])
        .args(extra)
        .output()
        .unwrap()
    };

    // Given/When: a database already in the current format, previewed and applied.
    for extra in [&[][..], &["--apply"][..]] {
        let result = run(extra);

        // Then: the JSON report says so, and no backup is made.
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let summary: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(summary["already_converted"], true);
        assert_eq!(
            summary["scope"],
            "run_contexts, run_context_provenance, events"
        );
        assert!(summary["backup"].is_null());
    }

    // Given: a log that holds a committed write.
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute_batch("CREATE TABLE wal_refusal_fixture(id INTEGER PRIMARY KEY)")
        .unwrap();

    // When/Then: both modes fail with the refusal and say that the database is unchanged.
    for extra in [&[][..], &["--apply"][..]] {
        let result = run(extra);
        assert!(!result.status.success());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("non-empty WAL"), "{stderr}");
        assert!(stderr.contains("the database was not changed"), "{stderr}");
        assert!(!stderr.contains("the database was changed"), "{stderr}");
        assert!(
            !stderr.contains("recover only from the verified backup"),
            "{stderr}"
        );
    }
}

// Offline maintenance next to a running core (ADR 0045): a core holds the database lease
// shared for as long as its writer lives (`shared_with_wait` is what the host takes), and
// every offline command must refuse to start while that lease is held, change nothing, and
// create nothing (no backup, no extra lock file).
mod live_core {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use storage::{Storage, StorageConfig, shared_with_wait, try_exclusive};

    use super::parse;

    struct Place {
        _dir: tempfile::TempDir,
        root: PathBuf,
        db: PathBuf,
    }

    /// A current-format database whose maintenance lease file already exists, as it does
    /// once any current evorch has run on it.
    fn place() -> Place {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let db = root.join("events.db");
        Storage::open(StorageConfig {
            db_path: db.clone(),
            ..Default::default()
        })
        .unwrap()
        .close();
        // The lease is released again; its file stays (it is never unlinked).
        assert!(db.with_extension("db.maintenance-lock").exists());
        Place {
            root: root.join("ownership"),
            db,
            _dir: dir,
        }
    }

    /// Everything the directory holds, with the bytes of every file.
    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let bytes = std::fs::read(entry.path()).unwrap_or_default();
                (entry.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect();
        files.sort();
        files
    }

    /// Every offline command, in both modes where it has two.
    fn commands() -> Vec<Vec<&'static str>> {
        vec![
            vec!["strip-task-progress-cursor"],
            vec!["strip-task-progress-cursor", "--apply"],
            vec!["strip-task-progress-cursor", "--apply", "--no-backup"],
            vec!["preview-task-progress-retention"],
            vec!["compact-events"],
            vec!["compact-events", "--apply"],
            vec!["vacuum"],
            vec!["vacuum", "--apply"],
            vec!["convert-bodies"],
            vec!["convert-bodies", "--apply"],
        ]
    }

    fn refused(db: &Path, command: &[&str]) -> String {
        let mut argv = vec!["maintenance"];
        argv.extend(command);
        argv.extend(["--db", db.to_str().unwrap()]);
        evorch_offline::maintenance::run(parse(&argv).unwrap()).expect_err(&format!("{command:?}"))
    }

    // Given: a core holding the lease / When: any offline command targets the database,
    // under its own name or an alias / Then: it is refused before it touches anything.
    #[test]
    fn every_offline_command_is_refused_while_a_core_holds_the_lease() {
        let place = place();
        let dir = place.db.parent().unwrap().to_path_buf();
        let alias_dir = tempfile::tempdir().unwrap();
        let link = alias_dir.path().join("link.db");
        test_support::files::symlink_file(&place.db, &link).unwrap();
        let dir_link = alias_dir.path().join("dir");
        test_support::files::symlink_dir(&dir, &dir_link).unwrap();
        let dotted = dir.join(".").join("..").join(dir.file_name().unwrap());
        let aliases = [
            place.db.clone(),
            link,
            dir_link.join("events.db"),
            dotted.join("events.db"),
        ];

        let core = shared_with_wait(&place.db, &place.root, Duration::ZERO).unwrap();
        let before = snapshot(&dir);
        for alias in &aliases {
            for command in commands() {
                let error = refused(alias, &command);
                assert!(
                    error.contains("in use") || error.contains("offline maintenance"),
                    "{command:?} via {}: {error}",
                    alias.display()
                );
            }
        }
        assert_eq!(
            snapshot(&dir),
            before,
            "a refused command changed the directory"
        );
        drop(core);
    }

    // Given: the core exited / When: the same commands run / Then: the lease is free for
    // them (a refusal above was the core's, not a leftover), and a refused or failed
    // command leaves no lease behind.
    #[test]
    fn a_refusal_or_a_failure_leaves_no_lease_behind() {
        let place = place();
        let core = shared_with_wait(&place.db, &place.root, Duration::ZERO).unwrap();
        refused(&place.db, &["strip-task-progress-cursor", "--apply"]);
        drop(core);
        assert!(try_exclusive(&place.db, &place.root).unwrap().is_some());

        // A preview that succeeds, and an apply that fails after the lease was taken
        // (the file is not a database): both release it.
        let argv = ["maintenance", "preview-task-progress-retention", "--db"];
        let db = place.db.to_str().unwrap();
        evorch_offline::maintenance::run(parse(&[argv[0], argv[1], argv[2], db]).unwrap()).unwrap();
        assert!(try_exclusive(&place.db, &place.root).unwrap().is_some());

        let broken = place.db.with_file_name("broken.db");
        std::fs::write(&broken, b"not a database, not a database, not a database").unwrap();
        let before = std::fs::read(&broken).unwrap();
        for command in [
            &["vacuum", "--apply"][..],
            &["strip-task-progress-cursor", "--apply"],
            &["compact-events", "--apply"],
            &["convert-bodies", "--apply"],
        ] {
            let mut argv = vec!["maintenance"];
            argv.extend(command);
            argv.extend(["--db", broken.to_str().unwrap()]);
            assert!(
                evorch_offline::maintenance::run(parse(&argv).unwrap()).is_err(),
                "{command:?}"
            );
            assert_eq!(std::fs::read(&broken).unwrap(), before, "{command:?}");
            assert!(
                try_exclusive(&broken, &place.root).unwrap().is_some(),
                "{command:?} kept the lease"
            );
        }
    }

    // The binary, not only the library: exit status 1, an error on stderr, no JSON.
    #[test]
    fn the_command_line_refuses_with_exit_status_1_and_no_json() {
        let place = place();
        let core = shared_with_wait(&place.db, &place.root, Duration::ZERO).unwrap();
        let before = snapshot(place.db.parent().unwrap());
        let output = std::process::Command::new(
            std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
        )
        .args(["maintenance", "vacuum", "--apply", "--db"])
        .arg(&place.db)
        .output()
        .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert_eq!(snapshot(place.db.parent().unwrap()), before);
        drop(core);
    }

    /// A named pipe: opening it for reading or writing waits for the other side.
    #[cfg(unix)]
    fn fifo(dir: &Path) -> PathBuf {
        let path = dir.join("sidebar.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo");
        path
    }

    #[cfg(unix)]
    type SidebarWriter = std::fs::File;

    #[cfg(windows)]
    type SidebarWriter = tokio::net::windows::named_pipe::NamedPipeServer;

    #[cfg(windows)]
    fn sidebar_pipe(dir: &Path) -> (PathBuf, SidebarWriter) {
        use tokio::net::windows::named_pipe::ServerOptions;
        let name = PathBuf::from(format!(
            r"\\.\pipe\evorch-maintenance-{}-{}",
            std::process::id(),
            dir.file_name().unwrap().to_str().unwrap()
        ));
        let server = windows_security::with_private_security(|security| {
            // SAFETY: security is valid for this synchronous create call.
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(true)
                    .max_instances(1)
                    .reject_remote_clients(true)
                    .access_inbound(false)
                    .create_with_security_attributes_raw(&name, security.cast())
            }
        })
        .unwrap();
        (name, server)
    }

    struct Apply {
        child: tokio::process::Child,
        runtime: tokio::runtime::Runtime,
    }

    impl Apply {
        fn kill_and_wait(&mut self) {
            self.runtime.block_on(self.child.kill()).unwrap();
        }

        fn expect_success(mut self) {
            use tokio::io::AsyncReadExt;
            let mut stderr = self.child.stderr.take().unwrap();
            let mut bytes = Vec::new();
            let (status, _) = self
                .runtime
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(30), async {
                        tokio::try_join!(self.child.wait(), stderr.read_to_end(&mut bytes))
                    })
                    .await
                })
                .expect("apply timed out after sidebar EOF")
                .unwrap();
            assert!(status.success(), "{}", String::from_utf8_lossy(&bytes));
        }
    }

    impl Drop for Apply {
        fn drop(&mut self) {
            // Reap even if setup timed out or a lock assertion panicked.
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.runtime.block_on(self.child.kill());
            }
        }
    }

    /// The child opens the sidebar only after taking both the maintenance
    /// lease and SQLite's exclusive lock. Wait for the reader to connect,
    /// then hold the writer through the assertions. Closing it releases EOF.
    fn apply_blocked_in_its_critical_section(
        place: &Place,
    ) -> (Apply, SidebarWriter, tempfile::TempDir) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let enter = runtime.enter();
        let dir = place.db.parent().unwrap();
        #[cfg(unix)]
        let pipe = fifo(dir);
        #[cfg(windows)]
        let (pipe, writer) = sidebar_pipe(dir);
        let backup_dir = tempfile::tempdir().unwrap();
        let backup = backup_dir.path().join("backup.db");
        let child = tokio::process::Command::new(
            std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
        )
        .args(["maintenance", "compact-events", "--apply", "--db"])
        .arg(&place.db)
        .arg("--sidebar")
        .arg(&pipe)
        .arg("--backup")
        .arg(&backup)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
        drop(enter);
        let apply = Apply { child, runtime };
        #[cfg(unix)]
        let writer = std::fs::OpenOptions::new().write(true).open(&pipe).unwrap();
        #[cfg(windows)]
        apply
            .runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(30), writer.connect()).await
            })
            .expect("apply did not open the sidebar pipe")
            .unwrap();
        (apply, writer, backup_dir)
    }

    /// What every other party sees while the apply is inside its critical section.
    fn assert_everyone_else_is_kept_out(place: &Place) {
        assert!(
            shared_with_wait(&place.db, &place.root, Duration::ZERO).is_err(),
            "a core could start next to a running maintenance"
        );
        assert!(
            Storage::open(StorageConfig {
                db_path: place.db.clone(),
                ..Default::default()
            })
            .is_err(),
            "a writer could open the database during maintenance"
        );
        assert!(try_exclusive(&place.db, &place.root).unwrap().is_none());
        refused(&place.db, &["vacuum", "--apply"]);
        let inspected = evorch_offline::inspect::run(
            evorch_offline::inspect::parse_args(
                ["inspect", "--db", place.db.to_str().unwrap(), "storage"]
                    .into_iter()
                    .map(String::from),
            )
            .unwrap(),
        );
        assert!(inspected.unwrap_err().contains("offline maintenance"));
        let reader = rusqlite::Connection::open(&place.db).unwrap();
        reader.busy_timeout(Duration::ZERO).unwrap();
        assert!(
            reader
                .query_row("SELECT COUNT(*) FROM events", [], |row| row
                    .get::<_, i64>(0))
                .is_err(),
            "SQLite let another process read during the exclusive apply"
        );
    }

    // Given: an apply stopped in its critical section / When: a core, a writer, another
    // offline command, an inspection and a plain reader try to get in / Then: all are kept
    // out; and when the apply finishes the lease is free again and the work is done.
    #[test]
    fn an_apply_in_progress_keeps_every_writer_out_until_it_ends() {
        let place = place();
        let (child, writer, backup_dir) = apply_blocked_in_its_critical_section(&place);
        assert_everyone_else_is_kept_out(&place);

        drop(writer);
        child.expect_success();
        assert!(backup_dir.path().join("backup.db").exists());
        let lease = try_exclusive(&place.db, &place.root).unwrap();
        assert!(lease.is_some(), "the finished apply still holds the lease");
        drop(lease);
        Storage::open(StorageConfig {
            db_path: place.db.clone(),
            ..Default::default()
        })
        .unwrap()
        .close();
    }

    // Given: an apply stopped in its critical section / When: the process is killed /
    // Then: the operating system releases the lease and SQLite's lock with it, the
    // database is exactly as it was and passes its integrity check, and a writer can open it.
    #[test]
    fn a_killed_apply_releases_the_lease_and_leaves_the_database_as_it_was() {
        let place = place();
        let before = std::fs::read(&place.db).unwrap();
        let (mut child, writer, _backup_dir) = apply_blocked_in_its_critical_section(&place);
        assert_everyone_else_is_kept_out(&place);

        child.kill_and_wait();
        drop(writer);

        let lease = try_exclusive(&place.db, &place.root).unwrap();
        assert!(lease.is_some(), "the killed apply left the lease behind");
        drop(lease);
        let connection = rusqlite::Connection::open(&place.db).unwrap();
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        drop(connection);
        Storage::open(StorageConfig {
            db_path: place.db.clone(),
            ..Default::default()
        })
        .unwrap()
        .close();
        assert!(
            std::fs::read(&place.db).unwrap() == before,
            "the killed apply changed the database file"
        );
    }
}
