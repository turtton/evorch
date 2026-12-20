//! The window an Update starts, without a screen: the new window of the end-to-end tests of
//! `tests/update_restart.rs`. It is started the way the product's window is
//! (`--config-dir D --update-handoff-fd N --expect-core-pid P`), connects through the same
//! actor and reports through the same handoff, and then stays until it is ended. A window is
//! "drawn" as soon as it exists, since there is no first frame to wait for.
#[cfg(windows)]
mod windows_update_gui;

#[cfg(windows)]
fn main() {
    windows_update_gui::run();
}

#[cfg(not(windows))]
use gui::core_client::{
    Shared,
    connection::serve,
    update::handoff::{Expect, drive},
};
#[cfg(not(windows))]
use std::sync::{Arc, Mutex};

#[cfg(not(windows))]
fn main() {
    let mut args = std::env::args().skip(1);
    let (mut config_dir, mut fd, mut core, mut binary) = (None, None, None, None);
    while let Some(name) = args.next() {
        let value = args
            .next()
            .unwrap_or_else(|| panic!("{name} needs a value"));
        match name.as_str() {
            "--config-dir" => config_dir = Some(std::path::PathBuf::from(value)),
            "--update-handoff-fd" => fd = Some(value.parse::<i32>().expect("a descriptor")),
            "--expect-core-pid" => core = Some(value.parse::<u32>().expect("a process id")),
            "--core-binary" => binary = Some(std::path::PathBuf::from(value)),
            other => panic!("unknown argument {other}"),
        }
    }
    let config_dir = config_dir.expect("--config-dir");
    let mut expect = Expect::from_fd(
        fd.expect("--update-handoff-fd"),
        core.expect("--expect-core-pid"),
    )
    .expect("the handoff descriptor");
    expect.window_drawn();
    let identity = core_instance::ConfigIdentity::new(&config_dir).expect("config identity");
    // The window starts nothing while it reports, so this core is never started from here.
    let binary = core_launcher::CoreBinary::explicit(&binary.expect("--core-binary"))
        .expect("a core binary");
    let launcher =
        core_launcher::Launcher::new(identity, binary, gui::core_client::client_config())
            .expect("launcher");
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let shared = Arc::new(Mutex::new(Shared::default()));
            shared.lock().unwrap().update.handoff = Some(expect);
            let (_actions, rx) = tokio::sync::mpsc::channel(8);
            tokio::spawn(drive(shared.clone()));
            tokio::spawn(serve(launcher, rx, shared, egui::Context::default()));
            // Ended by a signal when the test is over.
            std::future::pending::<()>().await;
        });
}
