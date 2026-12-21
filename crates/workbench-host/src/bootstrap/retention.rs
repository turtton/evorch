//! The deletion of expired archived threads, run by the core (PR 09).
//!
//! The core is the one process that confirms a deletion: at start it takes the
//! database and ownership-root leases exclusively, runs the retention phase over
//! the sidebar it owns and then keeps both leases shared for its whole life. A
//! client (the GUI in client mode, the web adapter) never runs the phase: it has
//! no lease and no sidebar of its own, so a client that is closed, or none at
//! all, changes nothing about what is deleted. When another process holds a lease
//! (another core sharing the root), the core takes the shared leases only
//! and deletes nothing, as before.
//!
//! What a family may lose is decided in `storage`, not here: pinned, evaluation
//! sample and running families and a family with a prepared recovery claim are
//! never confirmed. A component that a committed, not superseded recovery
//! manifest depends on is never split: when the whole component can be deleted
//! it is deleted whole, otherwise none of it is (the closure of 06b). A sidebar
//! the core cannot read, or one whose families are not resolved, confirms
//! nothing.

use std::path::PathBuf;
use std::time::Duration;

use runtime::thread_retention::{
    RetentionError, StartupBudget, StartupPaths, StartupReport, run_exclusive_phase, startup_input,
};
use storage::thread_retention::ThreadRetentionPolicy;
use storage::{ExclusiveLeases, SharedLeases};
use workspace_state::SidebarStore;

use super::BootstrapError;
use crate::areas::workspace::sidebar_threads;

/// What the phase works on.
#[derive(Debug, Clone)]
pub struct RetentionPlan {
    pub db_path: PathBuf,
    pub ownership_root: PathBuf,
    /// The sidebar file the core owns. Without it nothing says what is
    /// archived, and nothing is deleted.
    pub sidebar_path: PathBuf,
    pub artifacts_dir: Option<PathBuf>,
    pub policy: ThreadRetentionPolicy,
    /// Archived threads still in this grace keep their scratch through the
    /// root-wide cold start sweep.
    pub archive_grace: crate::archive_grace::ArchiveGrace,
}

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

/// Runs the phase over the saved sidebar while `leases` proves the exclusivity.
///
/// # Errors
/// The sidebar cannot be read, or the phase fails before it confirmed anything
/// (see [`run_exclusive_phase`]).
pub fn run_phase(
    plan: &RetentionPlan,
    leases: &ExclusiveLeases,
) -> Result<StartupReport, PhaseError> {
    // No other evorch process runs while the leases are exclusive: the file needs
    // no advisory lock to be read.
    let document = SidebarStore::new(&plan.sidebar_path)
        .read_unlocked()
        .map_err(|error| PhaseError::Sidebar(error.to_string()))?;
    let paths = StartupPaths {
        db_path: plan.db_path.clone(),
        ownership_root: plan.ownership_root.clone(),
        sidebar_path: plan.sidebar_path.clone(),
        artifacts_dir: plan.artifacts_dir.clone(),
    };
    let now = now_nanos();
    let input = startup_input(&paths, sidebar_threads(&document.sidebar), now)?;
    // Readiness never explores or confirms new deletion candidates. Only the
    // activation-time online engine may do that; the exclusive startup path
    // retains oversized rows, artifact GC and scratch cleanup.
    let cleanup_only = ThreadRetentionPolicy {
        archived_delete_after_days: 0,
        ..plan.policy
    };
    Ok(run_exclusive_phase(
        leases,
        &paths,
        &cleanup_only,
        &input,
        &StartupBudget::default(),
        now,
    )?)
}

#[derive(Debug, thiserror::Error)]
pub enum PhaseError {
    #[error("the sidebar cannot be read: {0}")]
    Sidebar(String),
    #[error(transparent)]
    Retention(#[from] RetentionError),
}

/// Takes the leases the core runs with: exclusively first, to run the phase,
/// then shared for the life of the process. A phase that fails is logged and
/// the core still starts (nothing it did not confirm is deleted).
///
/// # Errors
/// A lease cannot be taken or stays exclusive in another process for `wait`.
pub fn acquire_leases(
    plan: &RetentionPlan,
    wait: Duration,
    scratch: &runtime::scratch::ThreadScratch,
) -> Result<SharedLeases, BootstrapError> {
    let started = std::time::Instant::now();
    // Sidebar absence does not prove another core is live. Root-wide scratch
    // cleanup uses the DB/root exclusive leases, independently of retention.
    let exclusive = storage::try_exclusive(&plan.db_path, &plan.ownership_root)?;
    let Some(exclusive) = exclusive else {
        return Ok(storage::shared_with_wait(
            &plan.db_path,
            &plan.ownership_root,
            wait.saturating_sub(started.elapsed()),
        )?);
    };
    sweep_scratch(plan, scratch);
    if plan.sidebar_path.exists() {
        match run_phase(plan, &exclusive) {
            Ok(report) => tracing::info!(
                target: "thread_retention",
                elapsed_ms = u64::try_from(report.elapsed.as_millis()).unwrap_or(u64::MAX),
                "core retention phase finished"
            ),
            Err(error) => {
                tracing::warn!(target: "thread_retention", %error, "core retention phase failed");
            }
        }
    }
    Ok(exclusive.downgrade(wait.saturating_sub(started.elapsed()))?)
}

/// Called only while the caller retains both exclusive maintenance leases.
fn sweep_scratch(plan: &RetentionPlan, scratch: &runtime::scratch::ThreadScratch) {
    let protected = (|| -> Result<_, BootstrapError> {
        let config = storage::StorageConfig {
            db_path: plan.db_path.clone(),
            ..Default::default()
        };
        let db = storage::Database::open(&config)?;
        if let runtime::thread_retention::BindingStatus::Mismatch(reason) =
            runtime::thread_retention::check_binding(
                &db,
                runtime::thread_retention::BindingPaths {
                    ownership_root: &plan.ownership_root,
                    sidebar_path: &plan.sidebar_path,
                },
            )?
        {
            tracing::warn!(%reason, "scratch sweep skipped: root binding mismatch");
            return Ok(None);
        }
        let mut threads = std::collections::HashSet::new();
        for graph in db.recovery_graph_headers()? {
            if graph.superseded {
                continue;
            }
            // A graph with no provable thread correspondence may still own
            // unbound run scratch. Preserve the entire root on uncertainty.
            if graph.bindings.is_empty() {
                tracing::info!("scratch sweep skipped: unresolved recovery membership");
                return Ok(None);
            }
            threads.extend(graph.bindings.into_iter().map(|(thread, _)| thread));
        }
        let Some(archived) = archive_grace_protected(plan, &db)? else {
            return Ok(None);
        };
        threads.extend(archived);
        Ok(Some(threads))
    })();
    match protected {
        Ok(Some(threads)) => scratch.sweep(&threads, false),
        // Each skip logged its own reason.
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, "scratch sweep skipped: recovery inventory unavailable")
        }
    }
}

/// The archived threads whose scratch the cold start sweep must keep for
/// their temporary file grace: a family archive within it, and an archive by a
/// close that is within it or whose current close cannot be matched (the
/// activated cleanup owner decides those). A family archive decides alone while
/// the family is archived, as the online cleanup does. Tombstoned threads get
/// no grace. Without a grace nothing is added and nothing is read.
///
/// `None` when what is archived cannot be established, so the root-wide sweep
/// waits for a later start: a close committed to the lane ledger but not yet
/// projected into the sidebar archives a subtree the file does not show, and a
/// sidebar that exists but cannot be read does not prove "no archive".
fn archive_grace_protected(
    plan: &RetentionPlan,
    db: &storage::Database,
) -> Result<Option<std::collections::HashSet<String>>, BootstrapError> {
    let grace = &plan.archive_grace;
    let mut kept = std::collections::HashSet::new();
    if grace.after_days() == 0 {
        return Ok(Some(kept));
    }
    if db.pending_close_projection_after(None)?.is_some() {
        tracing::info!("scratch sweep skipped: a lane close is not projected into the sidebar yet");
        return Ok(None);
    }
    match plan.sidebar_path.try_exists() {
        Ok(false) => return Ok(Some(kept)),
        Ok(true) => {}
        Err(error) => {
            tracing::info!(%error, "scratch sweep skipped: the archive state cannot be read");
            return Ok(None);
        }
    }
    let document = match SidebarStore::new(&plan.sidebar_path).read_unlocked() {
        Ok(document) => document,
        Err(error) => {
            tracing::info!(%error, "scratch sweep skipped: the archive state cannot be read");
            return Ok(None);
        }
    };
    let tombstones = db.tombstones()?;
    let now_ns = grace.now_ns();
    let family = document.sidebar.resolve_states();
    let effective = document.sidebar.resolve_effective_states();
    for thread in &document.sidebar.threads {
        let id = &thread.id;
        if tombstones.contains_thread(&id.to_string()) {
            continue;
        }
        let state = family.get(id);
        let keep = if let Some(state) = state.filter(|s| s.archived) {
            !grace.family_due(state, now_ns)
        } else if effective.get(id).is_some_and(|s| s.archived) {
            let due = state.is_some_and(workspace_state::ResolvedState::is_resolved)
                && crate::areas::workspace::close_archive::current_close_archive_at(
                    &document.sidebar,
                    id,
                    db,
                )?
                .is_some_and(|at| grace.close_due(at, now_ns));
            !due
        } else {
            false
        };
        if keep {
            kept.insert(id.to_string());
        }
    }
    Ok(Some(kept))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;

    fn fixture() -> (
        tempfile::TempDir,
        RetentionPlan,
        runtime::scratch::ThreadScratch,
        PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("threads");
        std::fs::create_dir(&root).unwrap();
        let plan = RetentionPlan {
            db_path: dir.path().join("events.db"),
            ownership_root: root.clone(),
            sidebar_path: dir.path().join("sidebar.json"),
            artifacts_dir: None,
            policy: ThreadRetentionPolicy::default(),
            archive_grace: crate::archive_grace::ArchiveGrace::new(1),
        };
        let scratch =
            runtime::scratch::ThreadScratch::for_ownership_root_in(dir.path(), &root).unwrap();
        let thread = scratch.thread_dir("cold-thread");
        let canonical = root.canonicalize().unwrap();
        let digest = format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes()));
        let prepared = sandbox::scratch::ScratchRoot::fixed_for_owner_in(
            dir.path(),
            &digest[..8],
            &digest,
            &canonical,
        )
        .unwrap()
        .prepare(sandbox::scratch::ScratchRoot::name_of_entry(
            thread.file_name().unwrap().to_str().unwrap(),
        ))
        .unwrap();
        assert_eq!(prepared, thread);
        let marker = thread.join("sentinel");
        std::fs::write(&marker, b"existing scratch").unwrap();
        (dir, plan, scratch, marker)
    }

    #[test]
    fn cold_start_without_sidebar_sweeps_only_inside_exclusive_leases() {
        let (_dir, plan, scratch, marker) = fixture();
        assert!(!plan.sidebar_path.exists());
        let leases = acquire_leases(&plan, Duration::ZERO, &scratch).unwrap();
        assert!(!marker.exists());
        assert!(
            storage::try_exclusive(&plan.db_path, &plan.ownership_root)
                .unwrap()
                .is_none()
        );
        assert!(!plan.ownership_root.join("owners.db").exists());
        drop(leases);
    }

    #[test]
    fn another_config_sharing_root_prevents_root_wide_sweep() {
        let (_dir, plan, scratch, marker) = fixture();
        let other_db = plan.db_path.with_file_name("other.db");
        let other =
            storage::shared_with_wait(&other_db, &plan.ownership_root, Duration::ZERO).unwrap();
        let leases = acquire_leases(&plan, Duration::ZERO, &scratch).unwrap();
        assert_eq!(std::fs::read(marker).unwrap(), b"existing scratch");
        drop((leases, other));
    }

    #[test]
    fn binding_mismatch_retains_scratch_even_when_no_core_is_running() {
        let (_dir, plan, scratch, marker) = fixture();
        std::fs::write(
            plan.ownership_root
                .join(runtime::thread_retention::binding::ROOT_BINDING_FILE),
            b"invalid old binding",
        )
        .unwrap();
        let leases = acquire_leases(&plan, Duration::ZERO, &scratch).unwrap();
        assert_eq!(std::fs::read(marker).unwrap(), b"existing scratch");
        drop(leases);
    }

    const DAY: i64 = 86_400 * 1_000_000_000;
    const NOW: i64 = 20_000 * DAY + 123_456_789;

    /// A thread scratch directory with a marker, made the way the fixture makes one.
    fn scratch_of(
        plan: &RetentionPlan,
        scratch: &runtime::scratch::ThreadScratch,
        thread: &str,
    ) -> PathBuf {
        let dir = scratch.thread_dir(thread);
        let canonical = plan.ownership_root.canonicalize().unwrap();
        let digest = format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes()));
        sandbox::scratch::ScratchRoot::fixed_for_owner_in(
            plan.ownership_root.parent().unwrap(),
            &digest[..8],
            &digest,
            &canonical,
        )
        .unwrap()
        .prepare(sandbox::scratch::ScratchRoot::name_of_entry(
            dir.file_name().unwrap().to_str().unwrap(),
        ))
        .unwrap();
        let marker = dir.join("sentinel");
        std::fs::write(&marker, thread).unwrap();
        marker
    }

    fn at(days: u32, now: i64) -> crate::archive_grace::ArchiveGrace {
        crate::archive_grace::ArchiveGrace::new(days).with_clock(move || now)
    }

    /// Saves `threads` (id, family archive time: `None` not archived,
    /// `Some(None)` archived before times were saved, `Some(Some(s))` at `s`).
    fn save_sidebar(plan: &RetentionPlan, threads: &[(&str, Option<Option<i64>>)]) {
        use workspace_state::{ProjectId, SidebarDocument, ThreadId, ThreadRecord};
        let mut document = SidebarDocument::default();
        document
            .sidebar
            .add_project(
                ProjectId::new("p"),
                "p",
                plan.ownership_root.parent().unwrap(),
            )
            .unwrap();
        for (id, _) in threads {
            document.sidebar.threads.push(ThreadRecord::new(
                ThreadId::new(*id),
                ProjectId::new("p"),
                *id,
            ));
        }
        document.sidebar.refresh_derived();
        for (id, archived) in threads {
            let Some(at) = archived else { continue };
            let id = ThreadId::new(*id);
            document
                .sidebar
                .set_family_archived(&id, true, at.unwrap_or(0))
                .unwrap();
            if at.is_none() {
                let key = document.sidebar.family_key(&id).unwrap();
                for family in &mut document.sidebar.families {
                    if family.key == key {
                        family.archived_at = None;
                    }
                }
            }
        }
        document.sidebar.refresh_derived();
        let store = SidebarStore::new(&plan.sidebar_path);
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }

    fn open_db(plan: &RetentionPlan) -> storage::Database {
        storage::Database::open(&storage::StorageConfig {
            db_path: plan.db_path.clone(),
            ..Default::default()
        })
        .unwrap()
    }

    // Given: family archives within the grace, at its exact end, without a time, tombstoned,
    // and a thread that is not archived / When: the cold start sweeps
    // Then: only the archive within its grace keeps its scratch
    #[test]
    fn cold_sweep_keeps_only_family_archives_within_their_grace() {
        let (_dir, mut plan, scratch, cold) = fixture();
        let now_s = NOW / 1_000_000_000;
        save_sidebar(
            &plan,
            &[
                ("fresh", Some(Some(now_s - 1))),
                ("due", Some(Some(now_s - 86_400 - 1))),
                ("legacy", Some(None)),
                ("tomb", Some(Some(now_s))),
                ("live", None),
            ],
        );
        drop(open_db(&plan));
        rusqlite::Connection::open(&plan.db_path)
            .unwrap()
            .execute(
                "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('tomb','tomb',0)",
                [],
            )
            .unwrap();
        let markers: Vec<_> = ["fresh", "due", "legacy", "tomb", "live"]
            .into_iter()
            .map(|id| (id, scratch_of(&plan, &scratch, id)))
            .collect();
        plan.archive_grace = at(1, NOW);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        for (id, marker) in &markers {
            assert_eq!(marker.exists(), *id == "fresh", "{id}");
        }
        assert!(!cold.exists(), "an unlisted thread is swept as before");

        // The same archive is swept by the first start after its grace ended.
        plan.archive_grace = at(1, (now_s - 1) * 1_000_000_000 + DAY);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(!markers[0].1.exists());
    }

    // Given: no grace / When: the cold start sweeps a fresh archive, even with a lane close not
    // projected yet / Then: it is swept at once, as before the setting existed
    #[test]
    fn zero_grace_sweeps_fresh_archives_even_with_a_pending_close() {
        let (_dir, mut plan, scratch, _) = fixture();
        let now_s = NOW / 1_000_000_000;
        save_sidebar(&plan, &[("fresh", Some(Some(now_s)))]);
        let (storage, _) = lane_closed_at(&plan, NOW);
        storage.close();
        assert!(
            open_db(&plan)
                .pending_close_projection_after(None)
                .unwrap()
                .is_some()
        );
        let marker = scratch_of(&plan, &scratch, "fresh");
        plan.archive_grace = at(0, NOW);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(!marker.exists());
    }

    // Given: a positive grace and a close not projected into the sidebar yet, or a sidebar that
    // cannot be read / When: the cold start runs / Then: the root-wide sweep waits, keeping even
    // scratch it would otherwise remove
    #[test]
    fn an_unprovable_archive_state_skips_the_root_wide_sweep() {
        let (_dir, mut plan, scratch, cold) = fixture();
        plan.archive_grace = at(1, NOW);
        std::fs::write(&plan.sidebar_path, b"{ not json").unwrap();
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(
            cold.exists(),
            "an unreadable sidebar proves no archive state"
        );

        save_sidebar(&plan, &[]);
        let (storage, _) = lane_closed_at(&plan, NOW);
        storage.close();
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(
            cold.exists(),
            "an unprojected close may archive this subtree"
        );

        // The same start without a grace sweeps as before.
        plan.archive_grace = at(0, NOW);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(!cold.exists());
    }

    /// A lead with an attached lane, saved in the sidebar, whose lane a human
    /// closed at `at_ns`, with the archive decided at once (not projected yet).
    fn lane_closed_at(plan: &RetentionPlan, at_ns: i64) -> (storage::Storage, String) {
        let storage = storage::Storage::open(storage::StorageConfig {
            db_path: plan.db_path.clone(),
            ..Default::default()
        })
        .unwrap();
        let project = plan
            .ownership_root
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let lane = close_lane_in(
            &storage.handle(),
            project,
            ("lane", "lane-thread", "open"),
            at_ns,
        );
        (storage, lane)
    }

    /// The ledger part of [`lane_closed_at`] on an open writer; `ids` are the lane id, its thread and
    /// its creation key.
    pub(super) fn close_lane_in(
        handle: &storage::StorageHandle,
        project: String,
        ids: (&str, &str, &str),
        at_ns: i64,
    ) -> String {
        use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
        let lane_id = ids.0;
        let lane = open_lane_in(handle, project, ids);
        let context = handle.lane_close_context(lane.clone()).unwrap();
        handle
            .close_lane(CloseLane {
                closer: LaneCloser::Human {
                    surface: "web".into(),
                    client_id: None,
                },
                kind: LaneCloseKind::Discarded,
                lane_id: lane.clone(),
                ready_seq: None,
                expected_management_revision: context.management_revision,
                expected_request_revision: context.request_revision,
                note: "ending this lane".into(),
                verification_id: None,
                at_ns,
            })
            .unwrap();
        // The close only starts the grace; the sweep decides the archive (here at the close time),
        // which leaves the projection pending as an unprojected close used to.
        assert_eq!(
            handle
                .archive_due_lane_close(at_ns, at_ns)
                .unwrap()
                .as_deref(),
            Some(lane_id)
        );
        lane
    }

    /// A lead and one attached lane of it in the ledger, not closed; returns the lane id.
    pub(super) fn open_lane_in(
        handle: &storage::StorageHandle,
        project: String,
        ids: (&str, &str, &str),
    ) -> String {
        use storage::lanes::{LaneBrief, LanePolicy, NewLane};
        let (lane_id, thread_id, creation_key) = ids;
        handle
            .upsert_run_context(&storage::RunContextRecord {
                run_id: "run-1".into(),
                role: "Orchestrator".into(),
                name: "chat:Orchestrator:lead".into(),
                parent_run_id: None,
                config_json: "{}".into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Done".into(),
                restorable: true,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
        handle
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "lead".into(),
                project_id: Some("p".into()),
                project_root: Some(project.clone()),
                root_run_id: Some("run-1".into()),
                chat_role: Some("Orchestrator".into()),
                ..Default::default()
            }])
            .unwrap();
        handle
            .create_lane(NewLane {
                lane_id: lane_id.into(),
                thread_id: thread_id.into(),
                origin_thread_id: "lead".into(),
                origin_run_id: "run-1".into(),
                creation_key: creation_key.into(),
                brief: LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "implement".into(),
                    inputs: vec![],
                    deliverables: vec!["patch".into()],
                    acceptance_criteria: vec!["tests".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
                start_seed: "seed".into(),
                project_id: None,
                project_root: Some(project),
                title: Some("lane".into()),
                at_ns: 1,
            })
            .unwrap()
            .lane
            .lane_id
    }

    /// The lead and its closed lane in the sidebar, with the close projected the
    /// way the activated owner projects it.
    fn projected_close(plan: &RetentionPlan, at_ns: i64) {
        save_sidebar(plan, &[("lead", None), ("lane-thread", None)]);
        let (storage, lane) = lane_closed_at(plan, at_ns);
        let store = SidebarStore::new(&plan.sidebar_path);
        {
            let lock = store.lock().unwrap();
            let mut document = store.read(&lock).unwrap();
            let record = open_db(plan).lane(&lane).unwrap().unwrap();
            document
                .sidebar
                .set_lane_link(
                    &workspace_state::ThreadId::new("lane-thread"),
                    workspace_state::LaneLink {
                        lane_id: lane.clone(),
                        origin_thread_id: workspace_state::ThreadId::new("lead"),
                        lead_thread_id: Some(workspace_state::ThreadId::new("lead")),
                        policy: workspace_state::LanePolicy::Attached,
                        management_revision: record.management_revision,
                        detached_since_management_revision: None,
                        close_archive: None,
                    },
                )
                .unwrap();
            document.sidebar.refresh_derived();
            store.write(&lock, &document).unwrap();
        }
        let area =
            crate::areas::workspace::WorkspaceArea::with_store(store, None, vec![], None, |_| {
                false
            })
            .with_mirror(storage.handle());
        let db = open_db(plan);
        area.project_pending_close(&db, &lane, false).unwrap();
        assert_eq!(db.pending_close_projection_after(None).unwrap(), None);
        drop((area, db));
        storage.close();
    }

    // Given: a thread archived only by a projected lane close at a nanosecond time
    // When: the cold start sweeps one nanosecond before and at the end of its grace
    // Then: the scratch is kept first and swept at the end; the lead, not archived, is swept
    #[test]
    fn cold_sweep_matches_a_close_only_archive_like_the_cleanup_owner() {
        let (_dir, mut plan, scratch, _) = fixture();
        projected_close(&plan, NOW);
        let lane = scratch_of(&plan, &scratch, "lane-thread");
        let lead = scratch_of(&plan, &scratch, "lead");
        plan.archive_grace = at(1, NOW + DAY - 1);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(lane.exists(), "the close's grace keeps the lane scratch");
        assert!(!lead.exists());
        plan.archive_grace = at(1, NOW + DAY);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(!lane.exists(), "a matched close past its grace is swept");
    }

    // Given: a projected close whose saved reason no longer matches the lane ledger
    // When: the cold start sweeps long after / Then: the scratch is kept for the activated owner
    #[test]
    fn cold_sweep_keeps_a_close_archive_it_cannot_match() {
        let (_dir, mut plan, scratch, _) = fixture();
        projected_close(&plan, NOW);
        let store = SidebarStore::new(&plan.sidebar_path);
        {
            let lock = store.lock().unwrap();
            let mut document = store.read(&lock).unwrap();
            let thread = document
                .sidebar
                .threads
                .iter_mut()
                .find(|t| t.id == workspace_state::ThreadId::new("lane-thread"))
                .unwrap();
            let reason = thread
                .lane
                .as_mut()
                .and_then(|link| link.close_archive.as_mut())
                .expect("the projection saved the close reason");
            reason.at_ns += 1;
            store.write(&lock, &document).unwrap();
        }
        let lane = scratch_of(&plan, &scratch, "lane-thread");
        plan.archive_grace = at(1, NOW + 30 * DAY);
        drop(acquire_leases(&plan, Duration::ZERO, &scratch).unwrap());
        assert!(lane.exists());
    }

    mod send_lock_measure;
}
