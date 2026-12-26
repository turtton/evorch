//! The Windows rules of names, private objects and leases (#1954).
//!
//! The tests which need a symbolic link fail, saying so, where one cannot be made.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::writer_leases::{DbWriterLease, WriterLeases, exclusive_writer_proof};
use super::*;
use crate::{Database, Storage, StorageConfig, try_exclusive};

const NO_SYMLINK: &str = "these tests need the right to create symbolic links";

fn config(path: impl Into<PathBuf>) -> StorageConfig {
    StorageConfig {
        db_path: path.into(),
        ..Default::default()
    }
}

/// A closed database with its leases, in a directory of its own.
fn seeded() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.db");
    Storage::open(config(&path)).unwrap().close();
    (dir, path)
}

/// Names and bytes. Only usable while no lease in `dir` is held: Windows locks are mandatory.
fn contents(dir: &Path) -> BTreeMap<OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let bytes = if entry.file_type().unwrap().is_file() {
                fs::read(entry.path()).unwrap()
            } else {
                Vec::new()
            };
            (entry.file_name(), bytes)
        })
        .collect()
}

#[test]
fn windows_temp_dir_is_exact() {
    // CI sets TMP to a long-named directory; every other test here depends on that.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.db");
    assert!(windows_security::exact_path(&path).unwrap().is_none());
}

/// Each of the three ways which takes a lock inside an ownership root. `Ok(false)` is the
/// core's degraded start without root authority.
type RootPath = (&'static str, fn(&Path, &Path) -> Result<bool, ()>);
const ROOT_PATHS: [RootPath; 3] = [
    ("startup lease", |db, root| {
        try_exclusive(db, root).map(|_| true).map_err(drop)
    }),
    ("writer lease", |db, root| {
        WriterLeases::acquire(db, root, Duration::ZERO)
            .map(|leases| leases.has_root_writer())
            .map_err(drop)
    }),
    ("maintenance proof", |db, root| {
        exclusive_writer_proof(db, root).map(|_| true).map_err(drop)
    }),
];

#[test]
fn an_ownership_root_is_created_private_or_refused_before_a_lock_is_made_in_it() {
    for (name, take) in ROOT_PATHS {
        let (dir, db) = seeded();
        let created = dir.path().join("new").join("root");
        assert_eq!(take(&db, &created), Ok(true), "{name}");
        windows_security::open_private(&created).unwrap();

        let shared_directory = dir.path().join("shared");
        fs::create_dir(&shared_directory).unwrap();
        assert_ne!(take(&db, &shared_directory), Ok(true), "{name}");
        assert!(contents(&shared_directory).is_empty(), "{name}");

        let target = dir.path().join("target");
        windows_security::ensure_private(&target).unwrap();
        let link = dir.path().join("link");
        symlink_dir(&target, &link).expect(NO_SYMLINK);
        assert_ne!(take(&db, &link), Ok(true), "{name}");
        assert!(contents(&target).is_empty(), "{name}");
    }
}

#[test]
fn a_held_ownership_root_cannot_be_renamed() {
    let (dir, db) = seeded();
    let root = dir.path().join("root");
    let moved = dir.path().join("moved");
    let refused_while = |held: &dyn std::fmt::Debug| {
        assert!(fs::rename(&root, &moved).is_err(), "{held:?}");
    };
    let released = || {
        fs::rename(&root, &moved).unwrap();
        fs::rename(&moved, &root).unwrap();
    };

    let exclusive = try_exclusive(&db, &root).unwrap().unwrap();
    refused_while(&exclusive);
    let shared = exclusive.downgrade(Duration::ZERO).unwrap();
    refused_while(&shared);
    let startup = shared.recovery_startup_complete(&db, &root).unwrap();
    let copy = startup.try_clone().unwrap();
    drop((shared, startup));
    refused_while(&copy);
    drop(copy);
    released();

    let writers = WriterLeases::acquire(&db, &root, Duration::ZERO).unwrap();
    refused_while(&writers);
    drop(writers);
    released();

    let proof = exclusive_writer_proof(&db, &root).unwrap();
    refused_while(&proof);
    drop(proof);
    released();
}

#[test]
fn a_preview_takes_only_an_existing_private_lease() {
    let (dir, db) = seeded();
    let lease = dir.path().join("events.db.maintenance-lock");
    let held = offline::preview_lease(&db).unwrap();
    assert!(fs::remove_file(&lease).is_err());
    drop(held);

    fs::remove_file(&lease).unwrap();
    assert!(offline::preview_lease(&db).is_err());
    assert!(!lease.exists());

    fs::write(&lease, b"").unwrap();
    assert!(offline::preview_lease(&db).is_err());

    fs::remove_file(&lease).unwrap();
    let target = dir.path().join("target");
    drop(
        windows_security::private_file(&target, windows_security::Disposition::CreateNew).unwrap(),
    );
    symlink_file(&target, &lease).expect(NO_SYMLINK);
    assert!(offline::preview_lease(&db).is_err());
}

/// Every entry which opens `path` refuses it.
fn assert_refused(path: &Path) {
    assert!(Storage::open(config(path)).is_err(), "{path:?}");
    assert!(Database::open(&config(path)).is_err(), "{path:?}");
    assert!(Database::open_for_inspection(path).is_err(), "{path:?}");
    assert!(Database::open_read_only(path).is_err(), "{path:?}");
    assert!(
        Database::open_read_only_immutable(path).is_err(),
        "{path:?}"
    );
    for apply in [false, true] {
        let options = StripOptions {
            apply,
            ..Default::default()
        };
        assert!(
            strip_task_progress_cursor(path, &options).is_err(),
            "{path:?}"
        );
    }
}

#[test]
fn a_symbolic_link_as_the_database_is_refused_without_touching_its_target() {
    let (target_dir, target) = seeded();
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("events.db");
    symlink_file(&target, &link).expect(NO_SYMLINK);
    fs::remove_file(target_dir.path().join("events.db.maintenance-lock")).unwrap();
    fs::remove_file(target_dir.path().join("events.db.writer-lock")).unwrap();
    let before = contents(target_dir.path());

    assert!(Storage::open(config(&link)).is_err());
    assert!(Database::open(&config(&link)).is_err());
    assert!(Database::open_for_inspection(&link).is_err());

    assert_eq!(contents(target_dir.path()), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn both_names_of_a_hard_link_are_refused_and_get_no_lease() {
    let (dir, db) = seeded();
    let other = tempfile::tempdir().unwrap();
    let alias = other.path().join("alias.db");
    fs::hard_link(&db, &alias).unwrap();
    let (before, before_alias) = (contents(dir.path()), contents(other.path()));

    assert_refused(&db);
    assert_refused(&alias);

    assert_eq!(contents(dir.path()), before);
    assert_eq!(contents(other.path()), before_alias);
}

#[test]
fn a_side_file_which_is_a_link_is_refused_before_sqlite_opens_it() {
    for suffix in ["-wal", "-shm", "-journal"] {
        let (dir, db) = seeded();
        let other = tempfile::tempdir().unwrap();
        let victim = other.path().join("victim");
        fs::write(&victim, b"not a side file").unwrap();
        let side = crate::db::suffixed_path(&db, suffix);
        let _ = fs::remove_file(&side);
        symlink_file(&victim, &side).expect(NO_SYMLINK);

        assert_refused(&db);

        assert_eq!(fs::read(&victim).unwrap(), b"not a side file", "{suffix}");
        assert!(dir.path().join(format!("events.db{suffix}")).is_symlink());
    }
}

#[test]
fn a_writer_binds_the_database_it_creates_and_refuses_another() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("events.db");
    let writer = DbWriterLease::shared(&db).unwrap();
    writer.validate(&db).unwrap();
    drop(Database::open(&config(&db)).unwrap());
    writer.bind_identity(&db).unwrap();
    fs::rename(&db, dir.path().join("old.db")).unwrap();
    assert!(writer.validate(&db).is_err());
    File::create(&db).unwrap();
    assert!(writer.validate(&db).is_err());
}

#[test]
fn an_accepted_name_reads_the_wal_and_leaves_checkpoints_free() {
    let (_dir, path) = seeded();
    let writer = Database::open(&config(&path)).unwrap();
    writer
        .conn
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    let count = |database: &Database| -> i64 {
        database
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap()
    };
    let before = count(&writer);
    writer
        .conn
        .execute(
            "INSERT INTO events(session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload, subkind)
             VALUES ('s', 1, 0, 0, 'Raw', '{}', 'Raw')",
            [],
        )
        .unwrap();

    let reader = Database::open_read_only(&path).unwrap();
    let inspected = Database::open_for_inspection(&path).unwrap();
    assert_eq!(
        (count(&reader), count(&inspected)),
        (before + 1, before + 1)
    );
    drop((reader, inspected));

    for mode in ["FULL", "TRUNCATE"] {
        let busy: i64 = writer
            .conn
            .query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(busy, 0, "{mode}");
    }
}

#[test]
fn any_other_spelling_is_refused_without_creating_a_file() {
    let (dir, _db) = seeded();
    let root = dir.path().to_str().unwrap();
    let before = contents(dir.path());
    let mut spellings = Vec::new();
    for name in ["events.db", "missing.db"] {
        spellings.extend([
            format!("{root}/{name}"),
            format!("{root}\\\\{name}"),
            format!("{root}\\.\\{name}"),
            format!(r"\\?\{root}\{name}"),
            format!("file:{root}\\{name}"),
            format!("{root}\\{name}."),
            format!("{root}\\{name}:x"),
            name.to_owned(),
        ]);
    }
    spellings.extend([
        format!("{root}\\EVENTS.DB"),
        format!("{root}\\EVENTS~1.DB"),
        format!("{root}\\NUL"),
        format!("{root}\\com1.db"),
    ]);
    for spelled in spellings {
        assert!(Storage::open(config(&spelled)).is_err(), "{spelled}");
        assert!(Database::open(&config(&spelled)).is_err(), "{spelled}");
    }
    assert_eq!(contents(dir.path()), before);

    // A link in the middle of the path, as a junction is.
    let elsewhere = tempfile::tempdir().unwrap();
    let link = elsewhere.path().join("link");
    symlink_dir(dir.path(), &link).expect(NO_SYMLINK);
    assert!(Storage::open(config(link.join("events.db"))).is_err());
    assert!(Storage::open(config(link.join("missing.db"))).is_err());
    assert_eq!(contents(dir.path()), before);
}

/// Every backup command with `--apply` and the backup `target` fails.
fn assert_backup_refused(db: &Path, target: &Path) {
    let backup = Some(target.to_path_buf());
    let strip = StripOptions {
        apply: true,
        backup: backup.clone(),
        ..Default::default()
    };
    assert!(
        strip_task_progress_cursor(db, &strip).is_err(),
        "strip {target:?}"
    );
    let compact = CompactOptions {
        apply: true,
        backup: backup.clone(),
        ..Default::default()
    };
    assert!(compact_events(db, &compact).is_err(), "compact {target:?}");
    let vacuum = VacuumOptions {
        apply: true,
        backup: backup.clone(),
    };
    assert!(vacuum_database(db, &vacuum).is_err(), "vacuum {target:?}");
    let convert = ConvertBodiesOptions {
        apply: true,
        backup,
        ..Default::default()
    };
    let failure = convert_bodies(db, &convert).unwrap_err();
    assert_eq!(failure.stage, "backup", "convert {target:?}");
    assert!(!failure.restore_required);
}

#[test]
fn a_refused_backup_destination_changes_nothing() {
    let (_source_dir, source) = seeded();
    // A database without any lease file: a refusal must not make one.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("events.db");
    fs::copy(&source, &db).unwrap();
    fs::write(dir.path().join("taken.db"), b"keep").unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let before = contents(dir.path());

    for target in [
        elsewhere.path().join("backup.db"),
        format!("{root}\\events.db-shm").into(),
        format!("{root}\\events.db-wal").into(),
        format!("{root}\\events.db-journal").into(),
        format!("{root}\\EVENTS.DB").into(),
        format!("{root}\\events.db:x.db").into(),
        format!("{root}\\bak~1.db").into(),
        format!("{root}\\taken.db").into(),
        format!("{root}/backup.db").into(),
        PathBuf::from("backup.db"),
    ] {
        assert_backup_refused(&db, &target);
    }

    assert_eq!(contents(dir.path()), before);
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[test]
fn a_backup_is_private_and_stays_the_reserved_file() {
    let (dir, db) = seeded();
    let backup = dir.path().join("backup.db");
    let connection = rusqlite::Connection::open(&db).unwrap();
    let reserved = offline::reserve_backup(&db, &backup).unwrap();
    let id = windows_security::open_object(&backup).unwrap().1.id;
    assert!(fs::remove_file(&backup).is_err());
    reserved.vacuum_from(&connection).unwrap();
    reserved.sync().unwrap();
    drop(connection);

    assert_eq!(windows_security::open_object(&backup).unwrap().1.id, id);
    windows_security::validate_private_file(&File::open(&backup).unwrap()).unwrap();

    let explicit = dir.path().join("explicit.db");
    let compacted = compact_events(
        &db,
        &CompactOptions {
            apply: true,
            backup: Some(explicit.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(compacted.backup.as_deref(), Some(explicit.as_path()));
    windows_security::validate_private_file(&File::open(&explicit).unwrap()).unwrap();
}

#[test]
fn a_live_read_is_refused_without_touching_a_file() {
    let (dir, db) = seeded();
    let before = contents(dir.path());
    assert!(Database::open_live_read_only(&db).is_err());
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn archive_blocker_cleanup_is_refused_before_any_file_is_touched() {
    let (dir, db) = seeded();
    let before = contents(dir.path());
    let preview = preview_archive_blocker_cleanup(&CleanupPreviewOptions {
        db: db.clone(),
        config_dir: dir.path().to_path_buf(),
        sidebar: dir.path().join("sidebar.json"),
    });
    assert!(preview.unwrap_err().to_string().contains("Windows"));
    let apply = apply_archive_blocker_cleanup(&CleanupApplyOptions {
        db,
        config_dir: dir.path().to_path_buf(),
        ownership_root: dir.path().join("root"),
        sidebar: dir.path().join("sidebar.json"),
        plan: dir.path().join("plan.json"),
        backup: dir.path().join("backup.db"),
    });
    assert!(apply.unwrap_err().to_string().contains("Windows"));
    assert_eq!(contents(dir.path()), before);
}
