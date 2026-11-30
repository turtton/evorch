use super::*;
use std::{
    cell::Cell,
    sync::{
        Barrier,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
};

thread_local! {
    pub(super) static BEFORE_GENERATION_RETIREMENT: Cell<Option<Box<dyn FnOnce()>>> =
        const { Cell::new(None) };
}

fn cores(count: u32) -> NonZeroU32 {
    NonZeroU32::new(count).unwrap()
}

#[test]
fn resolver_starts_only_after_the_common_parent_is_verified() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager::new(dir.path()));
    let (observed_tx, observed_rx) = mpsc::channel();
    let quota = dir
        .path()
        .join("app.slice")
        .join(format!("app-evorch{}.slice", "a".repeat(64)))
        .join("cpu.max");
    let budget = budget(
        2,
        &manager,
        Arc::new(move |_| {
            observed_tx.send(fs::read_to_string(&quota)).unwrap();
            Some(cores(1))
        }),
    );
    let placement = prepare_project(&budget, "/project").unwrap();
    assert_eq!(
        observed_rx
            .recv()
            .unwrap()
            .expect("verified parent before resolver starts"),
        "200000 100000\n"
    );
    assert_eq!(placement.project.unwrap().cores, cores(1));
}

fn prepare_project(budget: &Budget, root: &str) -> Option<Placement> {
    prepare_before(budget, Some(root), far_deadline())
}

fn far_deadline() -> Instant {
    Instant::now() + Duration::from_secs(86_400)
}

fn prepare_before(budget: &Budget, root: Option<&str>, deadline: Instant) -> Option<Placement> {
    budget
        .prepare_until(root.map(Path::new), deadline, |_| {
            unreachable!("test provides a backend")
        })
        .unwrap()
}

fn assert_parent_only(placement: Option<Placement>, manager: &FakeManager, count: u32) {
    let placement = placement.expect("placement with verified common quota");
    assert!(placement.project.is_none());
    assert_eq!(
        fs::read_to_string(under(&manager.fs, &placement.parent.cg).join("cpu.max")).unwrap(),
        format!("{} 100000\n", u64::from(count) * PERIOD)
    );
}

fn expired_project_wait(cell: &Resolution, _: Instant) -> (Option<NonZeroU32>, Instant) {
    let expired = Instant::now();
    (cell.wait_until(expired), expired)
}

#[test]
fn slow_project_resolution_falls_back_without_blocking_other_launches() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager::new(dir.path()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let mut budget = budget(
        2,
        &manager,
        Arc::new(move |root| {
            if root == Path::new("/slow") {
                entered_tx.send(()).ok()?;
                release_rx.lock().unwrap().recv().ok()?;
            }
            Some(cores(1))
        }),
    );
    let first = far_deadline();
    let second = first + Duration::from_secs(1);
    let waiting = Arc::new(Barrier::new(3));
    let expire = Arc::new(Barrier::new(3));
    budget.wait_project = Some(Box::new({
        let (waiting, expire) = (waiting.clone(), expire.clone());
        move |cell, deadline| {
            if deadline == first || deadline == second {
                waiting.wait();
                expire.wait();
                expired_project_wait(cell, deadline)
            } else {
                (cell.wait_until(deadline), deadline)
            }
        }
    }));
    std::thread::scope(|scope| {
        let a = scope.spawn(|| prepare_before(&budget, Some("/slow"), first));
        entered_rx.recv().unwrap();
        let b = scope.spawn(|| prepare_before(&budget, Some("/slow"), second));
        waiting.wait();
        let active = budget.state.lock().unwrap().projects.active();
        let plain = prepare_before(&budget, None, far_deadline());
        let other = prepare_project(&budget, "/other");
        let ready = prepare_project(&budget, "/other");
        let before = manager.state.lock().unwrap().commands;
        expire.wait();
        let a = a.join().unwrap();
        let b = b.join().unwrap();
        let after = manager.state.lock().unwrap().commands;
        let single_flight = entered_rx.try_recv().is_err();
        release_tx.send(()).unwrap();
        let late = prepare_project(&budget, "/slow");

        assert_eq!(active, 1);
        assert!(single_flight);
        assert_eq!(before, after, "no commands after waiting expires");
        for placement in [a, b, plain] {
            assert_parent_only(placement, &manager, 2);
        }
        for placement in [other, ready, late] {
            assert_eq!(placement.unwrap().project.unwrap().cores, cores(1));
        }
    });
    assert!(entered_rx.try_recv().is_err(), "reuse the late result");
}

#[test]
fn resolver_capacity_has_no_queue_and_is_reusable_after_publication() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager::new(dir.path()));
    let (a_tx, a_rx) = mpsc::channel();
    let (b_tx, b_rx) = mpsc::channel();
    let (a_rx, b_rx) = (Mutex::new(a_rx), Mutex::new(b_rx));
    let mut budget = budget(
        2,
        &manager,
        Arc::new(move |root| {
            match root.to_str().unwrap() {
                "/a" => a_rx.lock().unwrap().recv().ok()?,
                "/b" => b_rx.lock().unwrap().recv().ok()?,
                "/overflow" => (),
                _ => unreachable!(),
            }
            Some(cores(1))
        }),
    );
    budget.wait_project = Some(Box::new(expired_project_wait));
    for root in ["/a", "/b", "/overflow"] {
        assert_parent_only(prepare_project(&budget, root), &manager, 2);
    }
    let (a, b) = {
        let state = budget.state.lock().unwrap();
        assert_eq!(state.projects.active(), 2);
        assert!(state.projects.get(Path::new("/overflow")).is_none());
        (
            state.projects.get(Path::new("/a")).unwrap(),
            state.projects.get(Path::new("/b")).unwrap(),
        )
    };
    a_tx.send(()).unwrap();
    assert_eq!(a.wait_until(far_deadline()), Some(cores(1)));
    budget.wait_project = None;
    let retried = prepare_project(&budget, "/overflow").unwrap();
    b_tx.send(()).unwrap();
    assert_eq!(b.wait_until(far_deadline()), Some(cores(1)));
    assert_eq!(retried.project.unwrap().cores, cores(1));
}

#[test]
fn failed_thread_start_and_resolver_panic_release_the_slot_for_retry() {
    for fail_spawn in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(FakeManager::new(dir.path()));
        let calls = Arc::new(AtomicU32::new(0));
        let mut budget = budget(
            2,
            &manager,
            Arc::new({
                let calls = calls.clone();
                move |_| {
                    if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        assert!(fail_spawn, "injected resolver panic");
                    }
                    Some(cores(1))
                }
            }),
        );
        if fail_spawn {
            budget.start_project = |worker, root, resolve, cap| {
                drop(worker.task(root, resolve, cap));
            };
        }
        assert_parent_only(prepare_project(&budget, "/retry"), &manager, 2);
        assert_eq!(u32::from(!fail_spawn), calls.load(Ordering::Relaxed));
        assert_eq!(budget.state.lock().unwrap().projects.active(), 0);
        budget.start_project = ResolverWorker::start;
        let retried = prepare_project(&budget, "/retry").unwrap();
        assert_eq!(retried.project.unwrap().cores, cores(1));
    }
}

#[test]
fn dropping_the_budget_does_not_join_or_register_a_resolver() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager::new(dir.path()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let mut budget = budget(
        2,
        &manager,
        Arc::new(move |_| {
            entered_tx.send(()).ok()?;
            release_rx.lock().unwrap().recv().ok()?;
            Some(cores(1))
        }),
    );
    budget.wait_project = Some(Box::new(expired_project_wait));
    assert_parent_only(prepare_project(&budget, "/blocked"), &manager, 2);
    entered_rx.recv().unwrap();
    let cell = budget
        .state
        .lock()
        .unwrap()
        .projects
        .get(Path::new("/blocked"))
        .unwrap();
    let ledger = budget.ledger.clone();
    let before = manager.state.lock().unwrap().commands;
    drop(budget);
    assert!(ledger.workers().is_empty());
    release_tx.send(()).unwrap();
    assert_eq!(cell.wait_until(far_deadline()), Some(cores(1)));
    assert_eq!(manager.state.lock().unwrap().commands, before);
}

#[test]
fn project_timeout_after_resolution_or_during_leaf_setup_keeps_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager::new(dir.path()));
    let mut budget = budget(2, &manager, Arc::new(|_| Some(cores(1))));
    assert_parent_only(prepare_before(&budget, None, far_deadline()), &manager, 2);
    let commands = manager.state.lock().unwrap().commands;
    budget.wait_project = Some(Box::new(|cell, deadline| {
        let result = cell.wait_until(deadline);
        assert_eq!(result, Some(cores(1)));
        (result, Instant::now())
    }));
    assert_parent_only(prepare_project(&budget, "/leaf"), &manager, 2);
    assert_eq!(manager.state.lock().unwrap().commands, commands);

    budget.wait_project = None;
    manager.state.lock().unwrap().fail_next_write = Some(ErrorKind::TimedOut.into());
    let end = far_deadline();
    assert_parent_only(prepare_before(&budget, Some("/leaf"), end), &manager, 2);
    let state = manager.state.lock().unwrap();
    assert_eq!(state.commands - commands, 2, "lookup then timed-out create");
    assert!(
        state.deadlines[commands..]
            .iter()
            .all(|&(command, reap)| command == end - REAP && reap == end)
    );
}

#[test]
fn resolution_does_not_authorize_a_leaf_after_parent_or_manager_invalidation() {
    for invalidate_parent in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(FakeManager::new(dir.path()));
        let mut budget = budget(2, &manager, Arc::new(|_| Some(cores(1))));
        let parent = prepare_before(&budget, None, far_deadline())
            .unwrap()
            .parent;
        let quota = under(&manager.fs, &parent.cg).join("cpu.max");
        let capability = budget.capability.clone();
        budget.wait_project = Some(Box::new(move |cell, deadline| {
            let result = cell.wait_until(deadline);
            if invalidate_parent {
                fs::write(&quota, "max 100000\n").unwrap();
            } else {
                lock_capability(&capability).backend = None;
            }
            (result, deadline)
        }));
        let before = manager.state.lock().unwrap().commands;
        assert!(prepare_project(&budget, "/leaf").is_none());
        assert_eq!(manager.state.lock().unwrap().commands, before);
    }
}

#[test]
fn matching_manager_namespace_and_delegation_allow_creating_a_missing_app_slice() {
    use std::{os::unix::fs::symlink, sync::atomic::AtomicBool};
    let dir = tempfile::tempdir().unwrap();
    let proc = dir.path().join("proc-fixture");
    let core = proc.join("10");
    let systemd = proc.join("20");
    let manager = Arc::new(FakeManager {
        fs: dir.path().join("fs"),
        state: Mutex::default(),
    });
    fs::create_dir_all(&core).unwrap();
    fs::create_dir_all(&systemd).unwrap();
    symlink("10", proc.join("self")).unwrap();
    fs::write(systemd.join("comm"), "systemd\n").unwrap();
    fs::write(systemd.join("cmdline"), b"systemd\0--user\0").unwrap();
    fs::write(systemd.join("cgroup"), "0::/manager/init.scope\n").unwrap();
    fs::write(core.join("cgroup"), "0::/manager\n").unwrap();
    fs::create_dir_all(manager.fs.join("manager")).unwrap();
    fs::write(manager.fs.join("manager/cgroup.controllers"), "cpu memory").unwrap();
    let shared_namespace = AtomicBool::new(false);
    let discover = || {
        Backend::discover_at(
            manager.fs.clone(),
            &proc,
            10,
            manager.clone(),
            ":1.42",
            Instant::now() + PREPARE,
            |pid| {
                Ok(if pid == 20 && !shared_namespace.load(Ordering::Relaxed) {
                    "Pid:\t20\nNSpid:\t20\t2\n".into()
                } else {
                    format!("Pid:\t{pid}\nNSpid:\t{pid}\n")
                })
            },
        )
    };
    let denied = discover().unwrap_err();
    assert!(permanent(&denied));
    assert!(denied.to_string().contains("PID namespaces"));
    shared_namespace.store(true, Ordering::Relaxed);
    fs::write(systemd.join("cmdline"), b"systemd\0").unwrap();
    assert!(
        permanent(&discover().unwrap_err()),
        "matching ns is not sufficient if PID identity is uncertain"
    );
    assert_eq!(manager.state.lock().unwrap().writes, 0);
    fs::write(systemd.join("cmdline"), b"systemd\0--user\0").unwrap();
    assert!(!manager.fs.join("manager/app.slice").exists());
    let backend = discover().unwrap();
    let slice = Slice::new("app-evorch-test", &backend.app, cores(1));
    backend
        .ensure_slice(&slice, &mut HashMap::new(), Instant::now() + PREPARE)
        .unwrap();
    assert!(slice.matches(&manager.fs));
    fs::write(manager.fs.join("manager/cgroup.controllers"), "memory").unwrap();
    assert!(permanent(&discover().unwrap_err()));
}

#[test]
fn pidfd_namespace_coordinates_fail_closed_without_one_matching_pid() {
    assert!(!pidfd_in_proc_namespace("Pid:\t-1\nNSpid:\t-1", 42));
    assert!(!pidfd_in_proc_namespace("Pid:\t42\nNSpid:\t42\t1", 42));
    assert!(!pidfd_in_proc_namespace("Pid:\t42", 42));
    assert!(!pidfd_in_proc_namespace("Pid:\t123\nNSpid:\t123", 42));
    assert!(pidfd_in_proc_namespace("Pid:\t42\nNSpid:\t42", 42));
}

#[test]
fn permission_refusal_is_cached_but_timeout_and_missing_slice_are_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager {
        fs: dir.path().into(),
        state: Mutex::default(),
    });
    let budget = budget(1, &manager, Arc::new(|_| None));
    manager.state.lock().unwrap().fail_next_write = Some(ErrorKind::TimedOut.into());
    assert!(prepare_project(&budget, "/no-parent").is_none());
    {
        let state = budget.state.lock().unwrap();
        assert!(state.projects.get(Path::new("/no-parent")).is_none());
        assert_eq!(state.projects.active(), 0);
    }
    assert!(
        lock_capability(&budget.capability)
            .backend
            .as_ref()
            .unwrap()
            .is_ok()
    );
    let prepared = budget.prepare(None).unwrap().unwrap();
    assert_eq!(manager.state.lock().unwrap().writes, 2);
    let parent = prepared.parent;
    manager.state.lock().unwrap().units.remove(&parent.name);
    fs::remove_dir_all(under(&manager.fs, &parent.cg)).unwrap();
    assert!(
        budget.prepare(None).unwrap().is_some(),
        "disappeared slice is recreated"
    );
    manager.state.lock().unwrap().units.remove(&parent.name);
    fs::remove_dir_all(under(&manager.fs, &parent.cg)).unwrap();
    manager.state.lock().unwrap().fail_next_write = Some(manager_failure(
        &["call", DEST, SERVICE, MANAGER, "StartTransientUnit"],
        b"Call failed: Access denied\n",
    ));
    assert!(budget.prepare(None).unwrap().is_none());
    assert!(matches!(
        lock_capability(&budget.capability).backend,
        Some(Err(()))
    ));
    let commands = manager.state.lock().unwrap().commands;
    assert!(
        budget
            .prepare(Some(Path::new("/unused")))
            .unwrap()
            .is_none()
    );
    assert_eq!(manager.state.lock().unwrap().writes, 4);
    assert_eq!(manager.state.lock().unwrap().commands, commands);
    let state = budget.state.lock().unwrap();
    assert!(state.projects.get(Path::new("/unused")).is_none());
    assert_eq!(state.projects.active(), 0);
}

#[test]
fn only_confirmed_manager_diagnostics_disable_future_write_attempts() {
    let call = ["call", DEST, SERVICE, MANAGER, "StartTransientUnit"];
    assert_eq!(
        manager_failure(&call, b"Call failed: Access denied\n").kind(),
        ErrorKind::PermissionDenied
    );
    let property = [
        "get-property",
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "Features",
    ];
    let denied = manager_failure(
        &property,
        b"Failed to get property Features on interface org.freedesktop.DBus: Access denied\n",
    );
    assert!(permanent(&denied));
    assert!(access_denied(&denied));
    assert_eq!(
        manager_failure(&call, b"Call failed: Connection timed out\n").kind(),
        ErrorKind::TimedOut
    );
    assert!(!permanent(&manager_failure(
        &call,
        b"Call failed: Unit was collected\n"
    )));
    let lookup = [
        "call",
        DEST,
        SERVICE,
        MANAGER,
        "GetUnit",
        "s",
        "fixture.slice",
    ];
    assert_eq!(
        manager_failure(&lookup, b"Call failed: Unit fixture.slice not loaded.\n").kind(),
        ErrorKind::NotFound
    );
    assert!(!permanent(&manager_failure(
        &call,
        b"Call failed: Permission denied (custom)\n"
    )));
}

#[test]
fn busctl_stale_owner_api_and_connection_diagnostics_are_retriable() {
    let call = ["call", DEST, SERVICE, MANAGER, "GetUnit"];
    let get = ["get-property", DEST, SERVICE, MANAGER, "ControlGroup"];
    for (args, stderr, expected) in [
        (
            &call[..],
            "Call failed: The name is not activatable",
            StaleManager::Owner,
        ),
        (
            &call[..],
            "Call failed: Unknown method EvORCHReadOnlyProbeMissingMethod or interface org.freedesktop.systemd1.Manager.",
            StaleManager::Method,
        ),
        (
            &get[..],
            "Failed to get property ControlGroup on interface org.freedesktop.systemd1.Manager: Unknown object '/org/freedesktop/systemd1/EvORCHReadOnlyProbeMissingObject'.",
            StaleManager::Object,
        ),
        (
            &call[..],
            "Failed to connect to system scope bus via local transport: No such file or directory",
            StaleManager::Connection,
        ),
    ] {
        let error = manager_failure(args, stderr.as_bytes());
        assert_eq!(stale_manager(&error), Some(expected));
        assert!(!permanent(&error));
    }
}

#[test]
fn service_unknown_names_only_the_sent_unique_destination() {
    let call = ["call", ":1.99", SERVICE, MANAGER, "GetUnit"];
    let get = ["get-property", ":1.99", SERVICE, MANAGER, "ControlGroup"];
    for (args, stderr) in [
        (
            &call[..],
            "Call failed: The name :1.99 was not provided by any .service files",
        ),
        (
            &get[..],
            "Failed to get property ControlGroup on interface org.freedesktop.systemd1.Manager: The name :1.99 was not provided by any .service files",
        ),
    ] {
        let error = manager_failure(args, stderr.as_bytes());
        assert_eq!(stale_manager(&error), Some(StaleManager::Owner));
        assert!(!absent_initial_manager(&error));
        let different_owner = stderr.replace(":1.99", ":1.88");
        assert_eq!(
            stale_manager(&manager_failure(args, different_owner.as_bytes())),
            None
        );
    }
}

#[test]
fn initial_absence_disables_discovery_but_invalidation_keeps_recovery_retryable() {
    let lookup = [
        "call",
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetNameOwner",
    ];
    for stderr in [
        "Failed to connect to system scope bus via local transport: No such file or directory",
        "Failed to connect to system scope bus via local transport: Connection refused",
        "Call failed: Could not get owner of name 'org.freedesktop.systemd1': no such name",
    ] {
        let absent = || manager_failure(&lookup, stderr.as_bytes());
        let initial = Budget::new(
            &"a".repeat(64),
            cores(1),
            Arc::new(|_| None),
            SpawnLedger::new(),
        );
        // A transient connection error before discovery does not count as invalidating a verified backend.
        let transient = manager_failure(&lookup, b"Call failed: Connection reset by peer");
        assert!(
            initial
                .prepare_with(None, |_| Err(transient))
                .unwrap()
                .is_none()
        );
        assert!(
            initial
                .prepare_with(None, |_| Err(absent()))
                .unwrap()
                .is_none()
        );
        assert!(
            initial
                .prepare_with(None, |_| panic!(
                    "must not relaunch busctl after confirmed initial absence"
                ))
                .unwrap()
                .is_none()
        );

        let directory = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeManager::new(directory.path()));
        let recovering = budget(1, &fake, Arc::new(|_| None));
        let old = recovering.prepare(None).unwrap().unwrap();
        let stale = manager_failure(
            &["call", ":1.99", SERVICE, MANAGER, "StartTransientUnit"],
            b"Call failed: The name :1.99 was not provided by any .service files",
        );
        old.finish(Err(stale), Instant::now()).unwrap();
        assert!(
            recovering
                .prepare_with(None, |_| Err(absent()))
                .unwrap()
                .is_none()
        );
        let new = recovering
            .prepare_with(None, |_| {
                Ok(Backend::new(
                    Arc::new(FakeManager::new(directory.path())),
                    old.backend.fs.clone(),
                    old.backend.app.clone(),
                ))
            })
            .unwrap()
            .unwrap();
        assert!(new.current());
        assert!(!old.current());
    }
}

#[test]
fn contended_placement_never_waits_and_next_preparation_applies_its_failure() {
    let stale = "Call failed: The name :1.99 was not provided by any .service files";
    let denied = "Call failed: Access denied";
    for (diagnostics, disabled) in [
        (&[stale][..], false),
        (&[denied][..], true),
        (&[denied, stale][..], true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeManager::new(directory.path()));
        let budget = budget(1, &fake, Arc::new(|_| None));
        let placement = budget.prepare(None).unwrap().unwrap();
        let held = lock_capability(&budget.capability);
        // The guard can only be released after both placement operations return.
        assert!(!placement.current());
        for stderr in diagnostics {
            let error = manager_failure(
                &["call", ":1.99", SERVICE, MANAGER, "StartTransientUnit"],
                stderr.as_bytes(),
            );
            placement.finish(Err(error), Instant::now()).unwrap();
        }
        drop(held);
        assert!(
            !placement.current(),
            "known invalid generation cannot place"
        );

        let commands = fake.state.lock().unwrap().commands;
        fs::remove_file(under(&fake.fs, &placement.parent.cg).join("cpu.max")).unwrap();
        let next = budget
            .prepare_with(None, |_| {
                assert!(!disabled, "denial must not even attempt discovery");
                Ok(Backend::new(
                    Arc::new(FakeManager::new(directory.path())),
                    placement.backend.fs.clone(),
                    placement.backend.app.clone(),
                ))
            })
            .unwrap();
        assert_eq!(next.is_none(), disabled);
        assert!(!placement.current());
        assert_eq!(fake.state.lock().unwrap().commands, commands);
        if disabled {
            assert!(
                budget
                    .prepare_with(None, |_| panic!("must remain disabled"))
                    .unwrap()
                    .is_none()
            );
        } else {
            assert!(next.unwrap().current());
        }
    }
}

#[test]
fn denial_recorded_after_stale_observation_disables_without_rediscovery() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager::new(dir.path()));
    let budget = budget(1, &manager, Arc::new(|_| None));
    let stale = budget.prepare(None).unwrap().unwrap();
    let denied = stale.clone();
    let registration = ["call", ":1.99", SERVICE, MANAGER, "StartTransientUnit"];

    // Inject a second reply inside reconciliation while it holds the capability
    // lock. finish must record the denial but cannot reconcile it itself.
    BEFORE_GENERATION_RETIREMENT.set(Some(Box::new(move || {
        let denial = manager_failure(&registration, b"Call failed: Access denied");
        denied.finish(Err(denial), Instant::now()).unwrap();
    })));
    let owner_lost = manager_failure(&registration, b"Call failed: The name is not activatable");
    stale.finish(Err(owner_lost), Instant::now()).unwrap();
    assert!(BEFORE_GENERATION_RETIREMENT.take().is_none());

    let commands = manager.state.lock().unwrap().commands;
    let mut discoveries = 0;
    let next = budget
        .prepare_with(None, |_| {
            discoveries += 1;
            Ok(Backend::new(
                manager.clone(),
                stale.backend.fs.clone(),
                stale.backend.app.clone(),
            ))
        })
        .unwrap();
    let additional_commands = manager.state.lock().unwrap().commands - commands;
    assert_eq!((discoveries, additional_commands), (0, 0));
    assert!(next.is_none());
    let capability = lock_capability(&budget.capability);
    assert!(matches!(capability.backend, Some(Err(()))));
    assert!(capability.warned_stale.is_empty());
}

#[test]
fn stale_generations_rediscover_once_without_blocking_placement_or_reusing_the_owner() {
    use std::sync::mpsc;
    let directory = tempfile::tempdir().unwrap();
    let old = Arc::new(FakeManager::new(directory.path()));
    let budget = budget(1, &old, Arc::new(|_| None));
    let old_scope = budget.prepare(None).unwrap().unwrap();
    let same_scope = budget
        .prepare_with(None, |_| panic!("healthy generation must be reused"))
        .unwrap()
        .unwrap();
    assert!(old_scope.current());
    assert!(same_scope.current());

    let owner_lost = || {
        manager_failure(
            &["call", DEST, SERVICE, MANAGER, "StartTransientUnit"],
            b"Call failed: The name is not activatable",
        )
    };
    let report_late_replies = || {
        for stderr in [
            &b"Call failed: Access denied"[..],
            &b"Call failed: Unknown interface fixture"[..],
        ] {
            let error = manager_failure(
                &["call", DEST, SERVICE, MANAGER, "StartTransientUnit"],
                stderr,
            );
            old_scope.finish(Err(error), Instant::now()).unwrap();
        }
    };
    old_scope.finish(Err(owner_lost()), Instant::now()).unwrap();
    report_late_replies();
    assert!(lock_capability(&budget.capability).backend.is_none());

    let (finding_tx, finding_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let replacement = Arc::new(FakeManager::new(directory.path()));
    std::thread::scope(|scope| {
        let (budget, replacement, old_backend) = (&budget, &replacement, &old_scope.backend);
        let task = scope.spawn(move || {
            budget.prepare_with(None, |_deadline| {
                finding_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(Backend::new(
                    replacement.clone(),
                    old_backend.fs.clone(),
                    old_backend.app.clone(),
                ))
            })
        });
        finding_rx.recv().unwrap();
        let capability_available = budget.capability.try_lock().is_ok();
        release_tx.send(()).unwrap();
        assert!(
            capability_available,
            "placement must not block on discovery"
        );
        let new_scope = task.join().unwrap().unwrap().unwrap();
        assert!(is_current(&budget.capability, &new_scope.backend));
        assert!(!is_current(&budget.capability, &old_scope.backend));
        report_late_replies();
        assert!(
            is_current(&budget.capability, &new_scope.backend),
            "late reply belongs to the old generation"
        );
        new_scope.finish(Err(owner_lost()), Instant::now()).unwrap();
    });
    assert_eq!(
        lock_capability(&budget.capability).warned_stale,
        HashSet::from([StaleManager::Owner])
    );
    let rejected = budget
        .prepare_with(None, |_| {
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "PID namespace not verified",
            ))
        })
        .unwrap();
    assert!(rejected.is_none());
    assert_eq!(old.state.lock().unwrap().writes, 1);
    assert_eq!(replacement.state.lock().unwrap().writes, 1);
}

#[test]
fn external_cpu_and_memory_boundaries_exclude_the_common_ancestor() {
    let tree = tempfile::tempdir().unwrap();
    let app = tree.path().join("app.slice");
    let middle = app.join("outside.slice");
    let leaf = middle.join("outside.scope");
    fs::create_dir_all(&leaf).unwrap();
    for dir in [&app, &middle, &leaf] {
        fs::write(dir.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(dir.join("cpu.max"), "max 100000\n").unwrap();
        fs::write(dir.join("memory.max"), "max\n").unwrap();
        fs::write(dir.join("pids.max"), "64\n").unwrap();
    }
    let check = || {
        check_outer(
            tree.path(),
            Path::new("/app.slice/outside.slice/outside.scope"),
            Path::new("/app.slice/evorch.slice"),
        )
    };
    fs::write(app.join("cpu.max"), "200000 100000\n").unwrap();
    fs::write(app.join("memory.max"), "8589934592\n").unwrap();
    assert!(check().is_ok(), "ancestor CPU and memory remain effective");
    fs::write(leaf.join("cpu.max"), "100000 200000\n").unwrap();
    assert!(check().is_err(), "leaving a CPU-limited leaf");
    fs::write(leaf.join("cpu.max"), "max 100000\n").unwrap();
    fs::write(middle.join("memory.max"), "1024\n").unwrap();
    assert!(check().is_err(), "leaving a memory-limited intermediary");
    fs::write(middle.join("memory.max"), "max\n").unwrap();
    fs::remove_file(leaf.join("cpu.max")).unwrap();
    assert!(check().is_err(), "CPU is listed but max is missing");
    fs::write(leaf.join("cgroup.controllers"), "memory pids\n").unwrap();
    assert!(check().is_ok(), "CPU controller is known absent");
    fs::write(leaf.join("memory.max"), "unreadable-value\n").unwrap();
    assert!(check().is_err(), "memory value cannot be determined");
}

#[derive(Debug)]
struct FakeUnit {
    description: String,
    path: PathBuf,
    transient: bool,
}

#[derive(Debug, Default)]
struct FakeState {
    units: HashMap<String, FakeUnit>,
    creates: usize,
    updates: usize,
    deny_project: bool,
    commands: usize,
    deadlines: Vec<(Instant, Instant)>,
    writes: usize,
    fail_next_write: Option<io::Error>,
}

#[derive(Debug)]
struct FakeManager {
    fs: PathBuf,
    state: Mutex<FakeState>,
}
impl Manager for FakeManager {
    fn busctl(
        &self,
        args: &[&str],
        deadline: Instant,
        reap_deadline: Instant,
    ) -> io::Result<String> {
        let mut state = self.state.lock().unwrap();
        state.commands += 1;
        state.deadlines.push((deadline, reap_deadline));
        let to_object = |unit: &str| {
            format!(
                "/org/freedesktop/systemd1/unit/{}",
                unit.replace(['-', '.'], "_")
            )
        };
        if args[0] == "get-property" {
            if args[2] == SERVICE {
                assert_eq!(args[4], "ControlGroup");
                return Ok("s \"/manager\"".to_owned());
            }
            let unit = state
                .units
                .iter()
                .find_map(|(key, u)| (to_object(key) == args[2]).then_some(u))
                .unwrap();
            return Ok(match args[4] {
                "Description" => format!("s \"{}\"", unit.description),
                "ControlGroup" => format!("s \"{}\"", unit.path.display()),
                "Transient" => format!("b {}", unit.transient),
                p => panic!("unexpected property {p}"),
            });
        }
        let name = args[6];
        if args[4] == "GetConnectionUnixProcessID" {
            assert_eq!(
                name, ":1.42",
                "verify the same owner chosen for manager calls"
            );
            return Ok("u 20".to_owned());
        }
        let set_quota = |path: &Path| {
            let key = args
                .iter()
                .position(|v| *v == "CPUQuotaPerSecUSec")
                .unwrap();
            let value: u64 = args[key + 2].parse().unwrap();
            let path = under(&self.fs, path);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("cpu.max"), format!("{} 100000\n", value / 10)).unwrap();
        };
        match args[4] {
            "GetUnit" => {
                if state.units.contains_key(name) {
                    Ok(format!("o \"{}\"", to_object(name)))
                } else {
                    Err(ErrorKind::NotFound.into())
                }
            }
            "StartTransientUnit" => {
                state.writes += 1;
                if let Some(error) = state.fail_next_write.take() {
                    return Err(error);
                }
                if name.contains("-p") && state.deny_project {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                assert_eq!(args[7], "fail");
                assert!(!state.units.contains_key(name), "foreign slice overwritten");
                let mut path = if self.fs.join("manager").exists() {
                    PathBuf::from("/manager/app.slice")
                } else {
                    PathBuf::from("/app.slice")
                };
                if let Some((parent, _)) = name.split_once("-p") {
                    path.push(format!("{parent}.slice"));
                }
                path.push(name);
                set_quota(&path);
                let description = args.iter().position(|v| *v == "Description").unwrap() + 2;
                state.units.insert(
                    name.to_owned(),
                    FakeUnit {
                        description: args[description].to_owned(),
                        path,
                        transient: true,
                    },
                );
                state.creates += 1;
                Ok("o \"/org/freedesktop/systemd1/job/1\"".into())
            }
            "SetUnitProperties" => {
                let unit = state.units.get(name).unwrap();
                assert!(unit.transient);
                assert_eq!(args[7], "true");
                set_quota(&unit.path);
                state.updates += 1;
                Ok(String::new())
            }
            m => panic!("unexpected method {m}"),
        }
    }
}

fn budget(n: u32, manager: &Arc<FakeManager>, resolve: Arc<ProjectLimit>) -> Budget {
    let budget = Budget::new(&"a".repeat(64), cores(n), resolve, SpawnLedger::new());
    lock_capability(&budget.capability).backend = Some(Ok(Backend::new(
        manager.clone(),
        manager.fs.clone(),
        "/app.slice".into(),
    )));
    budget
}

#[tokio::test]
async fn management_reap_uncertainty_records_only_on_the_core_ledger_with_or_without_job_ledger() {
    use crate::{ShellCpuBudget, ledger::ChildKind, owned::OwnedChild};
    for during_placement in [false, true] {
        for job_ledger in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let manager = Arc::new(FakeManager::new(dir.path()));
            let mut budget = budget(1, &manager, Arc::new(|_| None));
            if during_placement {
                let backend = lock_capability(&budget.capability)
                    .backend
                    .as_mut()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .clone();
                let app = unified(Path::new("/proc/self/cgroup")).unwrap();
                let slice = Slice::new(&budget.name, &app, budget.cores);
                let path = under(&manager.fs, &slice.cg);
                fs::create_dir_all(&path).unwrap();
                fs::write(path.join("cpu.max"), "100000 100000").unwrap();
                budget
                    .state
                    .get_mut()
                    .unwrap()
                    .verified
                    .insert(slice.name.clone(), slice.verify(&manager.fs).unwrap());
                lock_capability(&budget.capability).backend = Some(Ok(Backend { app, ..backend }));
            } else if !job_ledger {
                budget.ledger.close_fence();
            }
            manager.state.lock().unwrap().fail_next_write =
                Some(io::Error::other(LaunchCleanupUnconfirmed));
            let ledger = budget.ledger.clone();
            let shell_cpu = Arc::new(ShellCpuBudget { linux: budget });
            let target = dir.path().join("must-not-commit");
            let cmd = OwnedCommand::new(target);
            let error = OwnedChild::spawn_blocking_with_cpu(
                job_ledger.then(|| ledger.clone()),
                ChildKind::ShellJob,
                None,
                cmd,
                Some(shell_cpu.for_project(None)),
            )
            .await
            .expect_err("management reap error must veto launch");
            assert!(
                error.get_ref().unwrap().is::<ManagerCleanupUnconfirmed>(),
                "{error:?}"
            );
            assert_eq!(manager.state.lock().unwrap().writes, 1);
            assert_eq!(ledger.child_stats().registered, 0);
            assert_eq!(ledger.child_stats().unconfirmed, 1);
            assert!(ledger.reap_all_children().await.is_err());
        }
    }
}

impl FakeManager {
    fn new(path: &Path) -> Self {
        Self {
            fs: path.into(),
            state: Mutex::default(),
        }
    }
}

#[test]
fn concurrent_preparations_share_parent_and_project_policy_is_frozen() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager {
        fs: dir.path().to_owned(),
        state: Mutex::default(),
    });
    let changing = Arc::new(AtomicU32::new(2));
    let value = Arc::clone(&changing);
    let budget = budget(
        6,
        &manager,
        Arc::new(move |p| {
            Some(cores(if p == Path::new("/p") {
                value.load(Ordering::Relaxed)
            } else {
                8
            }))
        }),
    );
    let gate = Barrier::new(2);
    std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            gate.wait();
            prepare_project(&budget, "/p").unwrap()
        });
        gate.wait();
        assert!(prepare_project(&budget, "/q").unwrap().project.is_none());
        assert_eq!(a.join().unwrap().project.unwrap().cores, cores(2));
    });
    assert_eq!(manager.state.lock().unwrap().creates, 2);
    changing.store(4, Ordering::Relaxed);
    let p = prepare_project(&budget, "/p").unwrap();
    assert_eq!(p.project.unwrap().cores, cores(2));
    assert_eq!(manager.state.lock().unwrap().updates, 0);
}

#[test]
fn restart_updates_owned_slice_and_an_implicit_unlimited_slice_is_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(FakeManager {
        fs: dir.path().to_owned(),
        state: Mutex::default(),
    });
    let old = budget(6, &manager, Arc::new(|_| None));
    let parent = old.prepare(None).unwrap().unwrap().parent;
    let next = budget(2, &manager, Arc::new(|_| Some(cores(1))));
    manager.state.lock().unwrap().deny_project = true;
    let fallback = prepare_project(&next, "/denied").unwrap();
    assert!(fallback.project.is_none());
    assert_eq!(fallback.parent.cores, cores(2));
    {
        let mut s = manager.state.lock().unwrap();
        assert_eq!((s.creates, s.updates), (1, 1));
        s.units.get_mut(&parent.name).unwrap().transient = false;
    }
    fs::write(
        under(dir.path(), &parent.cg).join("cpu.max"),
        "max 100000\n",
    )
    .unwrap();
    assert!(next.prepare(None).unwrap().is_none());
    assert_eq!(manager.state.lock().unwrap().updates, 1);
    manager.state.lock().unwrap().units.remove(&parent.name);
    fs::remove_dir_all(under(dir.path(), &parent.cg)).unwrap();
    assert!(next.prepare(None).unwrap().is_some());
    assert_eq!(manager.state.lock().unwrap().creates, 2);
}
