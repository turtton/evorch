//! Exercise the platform origin probe through the shared queue. Use a
//! mismatched FILETIME to model a PID that Windows has already recycled.
use runtime::{learning_jobs::*, producer::ProducerGate};
use storage::{Storage, StorageConfig};

#[test]
fn windows_learning_origins_preserve_legacy_rows_and_never_replay_started_jobs() {
    use LearningJobState::{Abandoned, Pending};
    use LearningOriginKind::{Core, Gui};
    use OriginLiveness::{Alive, Dead, Unknown};

    let temp = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: temp.path().join("jobs.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let queue = |origin| LearningJobQueue::new(storage.handle(), config.clone(), origin);
    let me = current_origin(Core, Some("config".into()));
    let probe = ProcOriginProbe::new(&me);
    let mut live = me.clone();
    live.instance = "sibling".into();
    assert_eq!(probe.liveness(&live), Alive);
    let mut old = live.clone();
    old.start_ticks = Some(me.start_ticks.unwrap() - 1);
    assert_eq!(probe.liveness(&old), Dead);
    for (pid, ticks, namespace, boot) in [
        (0, old.start_ticks, old.pid_ns.clone(), None),
        (me.pid, Some(0), old.pid_ns.clone(), None),
        (me.pid, None, old.pid_ns.clone(), None),
        (me.pid, old.start_ticks, Some("pid:[1]".into()), None),
        (
            me.pid,
            old.start_ticks,
            old.pid_ns.clone(),
            Some("other".into()),
        ),
    ] {
        assert_eq!(
            probe.liveness(&LearningOrigin {
                pid,
                start_ticks: ticks,
                pid_ns: namespace,
                boot_id: boot,
                ..old.clone()
            }),
            Unknown
        );
    }

    let mut legacy = old.clone();
    legacy.start_ticks = None;
    legacy.pid_ns = None;
    let mut gui = old.clone();
    gui.kind = Gui;
    gui.config_identity = None;
    let mut other = old.clone();
    other.config_identity = Some("other".into());
    let gate = ProducerGate::default();
    let permit = gate.try_enter().unwrap();
    for (task, mut owner) in [
        ("started", old.clone()),
        ("pending", old),
        ("gui", gui),
        ("foreign", other),
        ("legacy", legacy),
        ("live", live),
    ] {
        owner.instance = task.to_owned();
        let source = queue(owner);
        source
            .admit(AdmitRequest {
                task_id: task.into(),
                roots: vec![task.into()],
                goal: false,
                boundary: false,
                daily_limit: 20,
                project: "test".into(),
                source_run_id: task.into(),
                prompt: "test".into(),
                evidence_json: r#"{"records":[]}"#.into(),
                progress: Vec::new(),
            })
            .unwrap();
        if task == "started" {
            assert!(source.start_attempt(task, &permit).unwrap().is_some());
        }
    }

    let core = queue(me);
    assert_eq!(
        core.sweep_dead_origins(&probe).unwrap(),
        SweepReport {
            abandoned_started: 1,
            abandoned_gui_pending: 1,
            left_for_core: 2,
            origin_unknown: 1,
            origin_alive: 1,
        }
    );
    let adopted = core.rescan_core(&probe).unwrap();
    assert_eq!(adopted.len(), 1);
    assert_eq!(adopted[0].job.task_id, "pending");
    assert!(core.rescan_core(&probe).unwrap().is_empty());
    for task in ["started", "gui"] {
        assert_eq!(core.job(task).unwrap().unwrap().state, Abandoned);
    }
    for task in ["legacy", "live", "foreign"] {
        let untouched = core.job(task).unwrap().unwrap();
        assert_eq!(untouched.state, Pending);
        assert_eq!(untouched.origin.instance, task);
    }
}
