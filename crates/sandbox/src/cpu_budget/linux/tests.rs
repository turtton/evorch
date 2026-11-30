use super::*;
use std::sync::{
    Barrier,
    atomic::{AtomicU32, Ordering},
};

fn cores(count: u32) -> NonZeroU32 {
    NonZeroU32::new(count).unwrap()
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
}

#[derive(Debug)]
struct FakeManager {
    fs: PathBuf,
    state: Mutex<FakeState>,
}
impl Manager for FakeManager {
    fn busctl(&self, args: &[&str], _deadline: Instant) -> io::Result<String> {
        let mut state = self.state.lock().unwrap();
        let to_object = |unit: &str| {
            format!(
                "/org/freedesktop/systemd1/unit/{}",
                unit.replace(['-', '.'], "_")
            )
        };
        if args[0] == "get-property" {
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
                if name.contains("-p") && state.deny_project {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                assert_eq!(args[7], "fail");
                assert!(!state.units.contains_key(name), "foreign slice overwritten");
                let mut path = PathBuf::from("/app.slice");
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
    let budget = Budget::new(&"a".repeat(64), cores(n), resolve);
    budget.state.lock().unwrap().capability = Some(Ok(Backend {
        manager: manager.clone(),
        fs: manager.fs.clone(),
        app: "/app.slice".into(),
    }));
    budget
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
            budget.prepare(Some(Path::new("/p"))).unwrap().unwrap()
        });
        gate.wait();
        assert!(
            budget
                .prepare(Some(Path::new("/q")))
                .unwrap()
                .unwrap()
                .project
                .is_none()
        );
        assert_eq!(a.join().unwrap().project.unwrap().cores, cores(2));
    });
    assert_eq!(manager.state.lock().unwrap().creates, 2);
    changing.store(4, Ordering::Relaxed);
    let p = budget.prepare(Some(Path::new("/p"))).unwrap().unwrap();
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
    let fallback = next.prepare(Some(Path::new("/denied"))).unwrap().unwrap();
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
