//! A test-only executable with three roles. The outside observer outlives
//! the first Core and checks exclusion while its successor is waiting.
#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    windows::run();
}

#[cfg(windows)]
mod windows {
    use core_instance::{
        ConfigIdentity, Instance, InstanceError, LaunchGuard, MaintenanceGuard,
        handoff::{
            BlockedShutdownSignals, HandoffRecord, PinnedImage,
            boot::BootDeadline,
            entry::{BootMode, EntryOptions},
            receipt::RestartBootReceipt,
        },
        running_build_identity,
    };
    use std::os::windows::io::AsRawHandle;
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
        time::Duration,
    };
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::*};

    pub(super) fn run() {
        let entry = EntryOptions::parse(std::env::args_os().skip(1)).unwrap();
        if let BootMode::PlannedHandoff(planned) = entry.mode {
            // SAFETY: no user work or threads before the production entry.
            let result = unsafe { planned.inspect() };
            let root = PathBuf::from(&entry.args[0]);
            if entry.args[1] == "orphan" {
                assert!(result.is_err());
                fs::write(root.join("rejected"), "no commit").unwrap();
                return;
            }
            if entry.args[1] == "alternate" {
                assert_eq!(
                    std::env::current_exe().unwrap().canonicalize().unwrap(),
                    root.join("新しい Core/next.exe").canonicalize().unwrap()
                );
            }
            let entry = result.unwrap();
            let path = root.join("config");
            let canonical = path.canonicalize().unwrap();
            let config = ConfigIdentity::new(&canonical).unwrap();
            config.revalidate_directory(&path).unwrap();
            config.revalidate_directory(&canonical).unwrap();
            let (instance, proof) = Instance::adopt_handoff(&config, &root, entry).unwrap();
            assert_eq!(proof.config_identity(), config.identity());
            assert_eq!(proof.successor_epoch(), 42);
            assert!(proof.matches_predecessor(&running_build_identity().unwrap()));
            assert!(!proof.matches_predecessor("wrong predecessor"));
            assert_eq!(proof.nonce_hash(), "nonce");
            let instance = Arc::new(instance);
            assert!(instance.cold_boot_proof(43).is_err());
            assert!(matches!(
                MaintenanceGuard::inspect(config.config_dir()),
                Err(InstanceError::AlreadyRunning)
            ));
            fs::write(root.join("active"), "adopted").unwrap();
            wait(&root.join("finish"));
            drop(instance);
            return;
        }
        if entry.args.len() == 2 && entry.args[0] == "predecessor" {
            predecessor(Path::new(&entry.args[1]));
            return;
        }
        if entry.args.iter().any(|arg| arg == "--list") {
            return;
        }
        for scenario in ["cancel", "orphan", "commit", "alternate"] {
            observe(scenario);
        }
    }

    fn predecessor(root: &Path) {
        let signal = BlockedShutdownSignals::at_entry().unwrap();
        let config = ConfigIdentity::new(&root.join("config")).unwrap();
        let guard = LaunchGuard::acquire(&config).unwrap();
        let instance = Instance::acquire_default(&guard).unwrap();
        drop(guard);
        let receipt =
            RestartBootReceipt::restarting(&config, "planned".to_owned(), 41, 42).unwrap();
        config.write_restart_receipt(&receipt).unwrap();
        assert_eq!(config.read_restart_receipt().unwrap(), Some(receipt));
        let scenario = fs::read_to_string(root.join("mode")).unwrap();
        let path = std::env::current_exe().unwrap();
        let args = [root.as_os_str().to_owned(), scenario.as_str().into()];
        let record = || HandoffRecord {
            restart_id: "planned".to_owned(),
            config_identity: config.identity().to_owned(),
            predecessor_epoch: 41,
            successor_epoch: 42,
            nonce_hash: "nonce".to_owned(),
            successor_build: running_build_identity().unwrap(),
            boot_deadline: BootDeadline::start().unwrap(),
        };
        let mut ready = if scenario == "alternate" {
            let dir = root.join("新しい Core");
            windows_security::create_private(&dir).unwrap();
            let target = dir.join("next.exe");
            let copy = dir.join("copy.exe");
            let bad = dir.join("different.exe");
            fs::copy(&path, &target).unwrap();
            fs::copy(&path, &copy).unwrap();
            let mut altered = fs::read(&path).unwrap();
            altered[0] ^= 1;
            fs::write(&bad, altered).unwrap();
            assert!(PinnedImage::compatible(&bad).is_err());
            // Only the named installation path can measure a different
            // build. Neither the raw probe nor "current" can opt into this.
            for id in ["", "current", "../bad"] {
                assert!(PinnedImage::configured(id, &bad, &mut || Ok(())).is_err());
            }
            let measured = PinnedImage::configured("configured", &bad, &mut || Ok(())).unwrap();
            assert_ne!(measured.build(), running_build_identity().unwrap());
            assert!(
                instance
                    .prepare_pinned_handoff(&signal, &measured, &args, record())
                    .is_err()
            );
            let mut checks = 0;
            let cancelled = PinnedImage::configured("configured", &copy, &mut || {
                checks += 1;
                if checks >= 3 {
                    Err(std::io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            });
            assert!(matches!(cancelled, Err(e) if e.kind() == std::io::ErrorKind::Interrupted));
            fs::rename(&copy, dir.join("unpinned.exe")).unwrap();
            fs::rename(dir.join("unpinned.exe"), &copy).unwrap();
            drop(measured);
            assert!(core_instance::handoff::pin_running_image(&target).is_err());
            let pins = PinnedImage::compatible(&target).unwrap();
            assert!(pins.revalidate(&copy).is_err(), "same bytes in another PE");
            assert!(pins.revalidate(&path).is_err(), "cannot substitute current");
            assert!(fs::rename(&copy, &target).is_err(), "probe pins the binary");
            assert!(fs::rename(&dir, root.join("moved")).is_err());
            instance
                .prepare_pinned_handoff(&signal, &pins, &args, record())
                .unwrap()
        } else {
            instance
                .prepare_exec_handoff(&signal, &path, &args, record())
                .unwrap()
        };
        fs::write(root.join("prepared"), "waiting").unwrap();
        wait(&root.join("proceed"));
        match scenario.as_str() {
            "cancel" => {
                assert!(!ready.child_exited_for_test());
                ready.restore_failed_exec().unwrap();
                assert!(ready.child_exited_for_test());
            }
            // A predecessor that exits successfully without signalling
            // release must not silently authorize its waiting child.
            "orphan" => std::process::exit(0),
            "commit" | "alternate" => {
                // SAFETY: this fixture has no writers, other producers or threads.
                let error = unsafe { ready.raw_exec_under_latch() };
                panic!("transfer unexpectedly returned: {error}");
            }
            _ => unreachable!(),
        }
    }

    fn observe(scenario: &str) {
        let root = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let root = root.path();
        let path = root.join("handoff test.exe");
        fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
        fs::write(root.join("mode"), scenario).unwrap();
        let mut child = Command::new(path)
            .arg("predecessor")
            .arg(root)
            .spawn()
            .unwrap();
        wait(&root.join("prepared"));
        let config = ConfigIdentity::new(&root.join("config")).unwrap();
        let guard = LaunchGuard::acquire(&config).unwrap();
        assert!(!guard.lifetime_available().unwrap());
        assert!(!root.join("active").exists());
        if scenario == "alternate" {
            assert!(
                fs::rename(
                    root.join("新しい Core/copy.exe"),
                    root.join("新しい Core/next.exe")
                )
                .is_err()
            );
        }
        fs::write(root.join("proceed"), "go").unwrap();
        // SAFETY: the launcher owns this process handle until wait returns.
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 15_000) },
            WAIT_OBJECT_0
        );
        assert!(child.wait().unwrap().success());
        match scenario {
            "commit" | "alternate" => {
                assert!(!guard.lifetime_available().unwrap());
                wait(&root.join("active"));
                assert!(!guard.lifetime_available().unwrap());
                fs::write(root.join("finish"), "exit").unwrap();
            }
            "orphan" => wait(&root.join("rejected")),
            _ => (),
        }
        until(|| guard.lifetime_available().unwrap());
        assert!(!root.join("active").exists() || matches!(scenario, "commit" | "alternate"));
        eprintln!("Windows Core handoff {scenario} passed");
    }
    fn wait(path: &Path) {
        until(|| path.exists());
    }
    fn until(done: impl Fn() -> bool) {
        let begin = std::time::Instant::now();
        while !done() {
            assert!(
                begin.elapsed() < Duration::from_secs(20),
                "handoff timed out"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
