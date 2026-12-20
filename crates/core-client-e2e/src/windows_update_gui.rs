//! MSVC smoke exercises the product window and a separate retry case.
//! This program is never part of the desktop bundle.
use core_client_e2e::update_driver::Driver;
use core_launcher::{CoreBinary, Launcher, successor::EnvPolicy};
use gui::core_client::{
    Shared, client_config,
    connection::serve,
    run_after_update,
    update::{Choice, View, handoff, install, notice},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub fn run() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args[0] == "--config-dir" {
        assert_eq!(args[2], "--update-handoff-fd");
        assert_eq!(args[4], "--expect-core-pid");
        // SAFETY: the single-threaded entry point exclusively owns stdin.
        let expect = unsafe {
            handoff::Expect::from_stdin(args[3].parse().unwrap(), args[5].parse().unwrap())
        }
        .unwrap();
        let config = PathBuf::from(&args[1]);
        let marker = config.join("first-window");
        match std::fs::File::create_new(marker) {
            Ok(_) => return, // EOF without any report.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("{error}"),
        }
        gui::logging::init();
        run_after_update(config, "evorch".into(), Some(expect)).unwrap();
        return;
    }
    let config = Path::new(&args[0]);
    let original = Path::new(&args[1]);
    let new_gui = Path::new(&args[2]);
    let retry = args[3] == "retry";
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    if !retry {
        // Deliberately name this test process instead of the running Core.
        let (window, report) =
            handoff::spawn_gui(new_gui, config, std::process::id(), &EnvPolicy::current()).unwrap();
        runtime.block_on(async {
            assert_eq!(report.await.unwrap(), handoff::Report::Ended);
            loop {
                if let Some(status) = window.try_wait().unwrap() {
                    assert_eq!(status.code(), Some(handoff::EXIT_OTHER_CORE));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
    }
    let launcher = Launcher::new(
        core_instance::ConfigIdentity::new(config).unwrap(),
        CoreBinary::explicit(original).unwrap(),
        client_config(),
    )
    .unwrap();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (actions, rx) = tokio::sync::mpsc::channel(32);
    let actor = runtime.spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));
    let driver = Driver {
        runtime: &runtime,
        shared: &shared,
        actions: &actions,
    };
    let operation = driver.begin("bundle");
    let slot = shared.lock().unwrap().update.slot.clone();
    let ready_or_failed = |state: &Shared| {
        Driver::succeeded(state)
            || matches!(&state.update.view,
            View::Flow(flow) if !flow.choices.is_empty() || !flow.busy)
    };
    driver.until(ready_or_failed);
    if retry {
        let choices = {
            let state = shared.lock().unwrap();
            let View::Flow(flow) = &state.update.view else {
                unreachable!()
            };
            assert!(
                flow.choices
                    .iter()
                    .any(|button| button.choice == Choice::Retry),
                "missing retry: {:?}",
                flow.lines
            );
            assert_eq!(slot.spawns(), (1, 1));
            assert!(slot.holds_guard() && state.update.running());
            assert!(!config.join("update/last.json").exists());
            state.update.choices.clone().unwrap()
        };
        choices.send(Choice::Retry).unwrap();
        driver.until(|state| slot.spawns().1 == 2 && ready_or_failed(state));
    }
    {
        let state = shared.lock().unwrap();
        assert!(
            Driver::succeeded(&state),
            "update failed: {:?}",
            state.update.view
        );
        assert_eq!(state.update.stop_operation.as_ref(), Some(&operation));
    }
    assert_eq!(slot.spawns(), (1, if retry { 2 } else { 1 }));
    let own = install::own_exe().unwrap();
    let notice = notice::check(config, &own).expect("the old build offers the new GUI");
    assert_eq!(
        notice.gui.canonicalize().unwrap(),
        new_gui.canonicalize().unwrap()
    );
    assert!(notice::check(config, &notice.gui).is_none());
    slot.close();
    actor.abort();
    println!("Updated Desktop via {operation}, GUI retry = {retry}");
}
