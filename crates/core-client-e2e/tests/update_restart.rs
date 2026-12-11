#![cfg(target_os = "linux")]
//! The window's Update replaces a running core with the product, end to end.
//!
//! The window is the real connection actor (`gui::core_client`) in this process, driven with the
//! actions the Update tab sends. The core it replaces is the product (or, for a changed tool
//! catalog, the old-catalog ELF of the cold cache contract, wired like the product), and the
//! successor is the sealed product, started by the window's flow from a resolved build whose core
//! entry is a script. The script holds the successor before it executes the product until the
//! test has seen the old core gone and its seal unadopted, so the one process that starts is the
//! one that adopts the seal. The assertions are those of the cold cache contract
//! (`public_cold_cache`): the provider's wire, its prefix, affinity and the tool result, across
//! the replacement and into the next turns.
//!
//! The new window is `e2e-update-gui`, which reports through the product's own handoff. Every wait
//! is for an event of the window's state, a descriptor or a process; a hang is ended by the
//! runner's slow-timeout (.config/nextest.toml).
#[path = "../../evorch-core/shared-test-support/product_exec.rs"]
mod product_exec;
// Shared with the core's own tests; this binary uses part of each.
#[allow(dead_code)]
#[path = "../../evorch-core/shared-test-support/public_clean_stop.rs"]
mod public_clean_stop;
#[allow(dead_code)]
#[path = "../../evorch-core/shared-test-support/public_cold_cache.rs"]
mod public_cold_cache;
#[path = "../../evorch-core/shared-test-support/public_restart_product.rs"]
mod public_restart_product;
#[path = "../../evorch-core/tests/renderer_support/without_artifact_tool.rs"]
mod without_artifact_tool;

use gui::core_client::{
    Shared,
    connection::{Action, serve},
    update::{Choice, UpdateAction, View},
};
use product_exec::{artifact::ProductArtifact, env::IsolatedEnv, process::LaunchSpec};
use public_cold_cache::UpdateReplace;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// What the new window does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NewWindow {
    /// Reports through the handoff.
    Reports,
    /// Ends without reporting.
    Silent,
    /// Reports once the test has let it (a write to the gate).
    Gated,
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A resolved build: `root/bin/core` and `root/bin/gui` are scripts that start the product and
/// the new window in the environment `env` gives a product.
struct Build {
    _dir: tempfile::TempDir,
    root: PathBuf,
    resolver: PathBuf,
    core_pid: PathBuf,
    gui_pid: PathBuf,
    core_gate: PathBuf,
    gui_gate: PathBuf,
}

impl Build {
    fn new(artifact: &ProductArtifact, env: &IsolatedEnv, window: NewWindow) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("evorch-update-")
            .tempdir()
            .unwrap();
        let top = dir.path().canonicalize().unwrap();
        let root = top.join("root");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let core_pid = top.join("core.pid");
        let gui_pid = top.join("gui.pid");
        let gui_gate = top.join("gui.gate");
        for gate in [&core_gate_path(&top), &gui_gate] {
            rustix::fs::mknodat(
                rustix::fs::CWD,
                gate,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap();
        }
        let core_gate = core_gate_path(&top);
        let mut spec = LaunchSpec::new("unused");
        env.apply(
            &mut spec,
            &[(product_exec::launch::KEY_ENV, "f4p-offline-key".into())],
        );
        let mut environment = String::new();
        for (name, value) in spec.env_pairs() {
            environment.push_str(&format!(" {}", quoted(&format!("{name}={value}"))));
        }
        if let Some(value) = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE") {
            let pair = format!("EVORCH_PROCESS_GUARD_BUNDLE={}", value.to_string_lossy());
            environment.push_str(&format!(" {}", quoted(&pair)));
        }
        let cwd = quoted(spec.cwd().expect("the product's directory"));
        let run = |program: &str| format!("cd {cwd} && exec env -i{environment} {program}");
        let product = quoted(&artifact.path.display().to_string());
        let query = format!("exec env -i{environment} {product} \"$@\"");
        write_script(
            &root.join("bin/core"),
            &format!(
                "#!/bin/sh\n\
                 case \"$1\" in --describe-handoff|--print-renderer-helper) {query};; esac\n\
                 echo $$ > {pid}\n\
                 read _ < {gate}\n\
                 {start}\n",
                pid = quoted(&core_pid.display().to_string()),
                gate = quoted(&core_gate.display().to_string()),
                start = run(&format!("{product} \"$@\"")),
            ),
        );
        let new_window = quoted(env!("CARGO_BIN_EXE_e2e-update-gui"));
        let core = quoted(&root.join("bin/core").display().to_string());
        let gui = match window {
            NewWindow::Reports => format!(
                "echo $$ > {pid}\n{start}\n",
                pid = quoted(&gui_pid.display().to_string()),
                start = run(&format!("{new_window} --core-binary {core} \"$@\"")),
            ),
            NewWindow::Silent => format!(
                "echo $$ > {pid}\nexit 1\n",
                pid = quoted(&gui_pid.display().to_string()),
            ),
            NewWindow::Gated => format!(
                "echo $$ > {pid}\nread _ < {gate}\n{start}\n",
                pid = quoted(&gui_pid.display().to_string()),
                gate = quoted(&gui_gate.display().to_string()),
                start = run(&format!("{new_window} --core-binary {core} \"$@\"")),
            ),
        };
        write_script(&root.join("bin/gui"), &format!("#!/bin/sh\n{gui}"));
        let resolver = top.join("resolve.sh");
        write_script(
            &resolver,
            &format!(
                "#!/bin/sh\n{ln} -s {root} \"$1\" && echo {root}\n",
                ln = quoted(&tool("ln")),
                root = quoted(&root.display().to_string())
            ),
        );
        Self {
            _dir: dir,
            root,
            resolver,
            core_pid,
            gui_pid,
            core_gate,
            gui_gate,
        }
    }

    fn target(&self) -> String {
        format!(
            "\n[core.restart.targets.update]\nargv = [{resolver:?}, \"{{out_link}}\"]\n\
             gui_suffix = \"bin/gui\"\ncore_suffix = \"bin/core\"\nresolve_timeout_secs = 60\n",
            resolver = self.resolver.display().to_string(),
        )
    }

    fn pid(file: &Path) -> Option<u32> {
        std::fs::read_to_string(file).ok()?.trim().parse().ok()
    }
}

/// The resolver runs with no search path, so the script names its tools in full.
fn tool(name: &str) -> String {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{name} is on the search path"))
        .display()
        .to_string()
}

fn core_gate_path(top: &Path) -> PathBuf {
    top.join("core.gate")
}

fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// End a child of this test process and wait for it to exit. The signal goes through a pidfd opened
/// for it now, and only if it is still a child of this process: a number whose process was
/// collected and given to another is left alone. The same descriptor says when it exited.
fn end_child(pid: u32) {
    use rustix::{
        event::{PollFd, PollFlags, poll},
        process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
    };
    let Some(number) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    // A process that is already gone cannot be opened: that is the exit.
    let Ok(fd) = pidfd_open(number, PidfdFlags::empty()) else {
        return;
    };
    let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let rest = stat.rsplit_once(')')?.1;
            rest.split_whitespace().nth(1)?.parse::<u32>().ok()
        });
    if parent != Some(std::process::id()) {
        return;
    }
    let _ = pidfd_send_signal(&fd, Signal::TERM);
    poll(&mut [PollFd::new(&fd, PollFlags::IN)], None).unwrap();
}

/// The window an Update runs in, and the build it resolves to.
struct Window {
    runtime: tokio::runtime::Runtime,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    actor: Option<tokio::task::JoinHandle<()>>,
    mode: NewWindow,
    build: Option<Build>,
    artifact: ProductArtifact,
    config_dir: PathBuf,
}

impl Window {
    fn new(artifact: &ProductArtifact, mode: NewWindow) -> Self {
        Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            shared: Arc::new(Mutex::new(Shared::default())),
            actions: tokio::sync::mpsc::channel(1).0,
            actor: None,
            mode,
            build: None,
            artifact: artifact.clone(),
            config_dir: PathBuf::new(),
        }
    }

    fn until(&self, ready: impl Fn(&Shared) -> bool) {
        let shared = self.shared.clone();
        self.runtime.block_on(async move {
            let changed = shared.lock().unwrap().changed.clone();
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if ready(&shared.lock().unwrap()) {
                    return;
                }
                notified.await;
            }
        });
    }

    fn send(&self, action: UpdateAction) {
        let actions = self.actions.clone();
        self.runtime
            .block_on(async move { actions.send(Action::Update(action)).await.unwrap() });
    }

    /// Connect, read the targets, build, confirm and start; returns the stop's operation id.
    fn build(&self) -> &Build {
        self.build.as_ref().expect("the update was begun")
    }

    fn run_update(&mut self, socket: &Path, env: &IsolatedEnv) -> String {
        self.config_dir = env.config_dir();
        self.build = Some(Build::new(&self.artifact, env, self.mode));
        let config = std::fs::read_to_string(self.config_dir.join("config.toml")).unwrap();
        std::fs::write(
            self.config_dir.join("config.toml"),
            format!("{config}{}", self.build().target()),
        )
        .unwrap();
        let identity = core_instance::ConfigIdentity::new(&self.config_dir).unwrap();
        let launcher = core_launcher::Launcher::with_socket(
            identity,
            core_launcher::CoreBinary::explicit(&self.artifact.path).unwrap(),
            gui::core_client::client_config(),
            socket.to_path_buf(),
        )
        .unwrap();
        let (actions, rx) = tokio::sync::mpsc::channel(32);
        self.actions = actions;
        let shared = self.shared.clone();
        self.actor =
            Some(
                self.runtime
                    .spawn(serve(launcher, rx, shared, egui::Context::default())),
            );
        self.until(|s| s.connected);
        self.send(UpdateAction::Targets);
        self.until(|s| s.update.targets.is_some() || s.update.unavailable);
        {
            let state = self.shared.lock().unwrap();
            let targets = state
                .update
                .targets
                .as_ref()
                .expect("the core offers Update");
            assert_eq!(
                targets.ids,
                ["update"],
                "the target saved after the core started"
            );
        }
        let serial = self.shared.lock().unwrap().update.serial;
        self.send(UpdateAction::Build {
            target: "update".into(),
            serial,
        });
        self.until(|s| matches!(s.update.view, View::Prepared(_)) || s.update.error.is_some());
        assert!(
            matches!(self.shared.lock().unwrap().update.view, View::Prepared(_)),
            "build failed: {:?}",
            self.shared.lock().unwrap().update.error
        );
        // The tab shows the confirmation before the counts are read, as the click that asks for them does.
        {
            let mut state = self.shared.lock().unwrap();
            let View::Prepared(prepared) = state.update.view.clone() else {
                unreachable!()
            };
            state.update.view = View::Confirming {
                prepared,
                counts: None,
            };
        }
        self.send(UpdateAction::Confirm { serial });
        self.until(|s| {
            matches!(
                &s.update.view,
                View::Confirming {
                    counts: Some(_),
                    ..
                }
            )
        });
        let (projection, counts) = {
            let state = self.shared.lock().unwrap();
            let View::Confirming { counts, .. } = &state.update.view else {
                unreachable!()
            };
            (state.projection, counts.unwrap())
        };
        assert_eq!(
            counts.working, 0,
            "nothing is running: the conversation waits for the next message"
        );
        self.send(UpdateAction::Start {
            projection,
            serial,
            counts,
        });
        self.until(|s| s.update.stop_operation.is_some());
        self.shared
            .lock()
            .unwrap()
            .update
            .stop_operation
            .clone()
            .unwrap()
    }

    fn succeeded(shared: &Shared) -> bool {
        matches!(&shared.update.view,
            View::Flow(flow) if flow.steps.iter().all(|s| matches!(s, gui::core_client::update::StepState::Done)))
    }

    /// Let the held successor run the product; returns once it is the product.
    fn let_the_successor_start(&self) -> u32 {
        // Opening the gate for writing waits for the script to be reading it.
        std::fs::write(&self.build().core_gate, "go\n").unwrap();
        Build::pid(&self.build().core_pid).expect("the successor wrote its id before it waited")
    }

    fn end(&mut self) {
        let actions = self.actions.clone();
        self.runtime
            .block_on(async move { actions.send(Action::Shutdown).await.ok() });
        if let Some(actor) = self.actor.take() {
            self.runtime.block_on(actor).ok();
        }
    }
}

impl UpdateReplace for Window {
    fn begin(&mut self, socket: &Path, env: &IsolatedEnv) -> String {
        self.run_update(socket, env)
    }

    fn release(&mut self) -> u32 {
        let pid = self.let_the_successor_start();
        self.until(Self::succeeded);
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        assert_eq!(
            exe.as_deref(),
            Some(self.artifact.path.as_path()),
            "the successor is the product"
        );
        pid
    }

    fn finish(&mut self, successor: u32) {
        let record = std::fs::read_to_string(self.config_dir.join("update/last.json"))
            .expect("the update recorded itself");
        assert!(
            record.contains(&self.build().root.display().to_string()),
            "{record}"
        );
        assert_eq!(
            core_launcher::CrashBudget::recent_crashes(&self.config_dir).unwrap(),
            0,
            "the stop the update itself confirmed is no crash"
        );
        end_child(successor);
        if let Some(window) = Build::pid(&self.build().gui_pid) {
            end_child(window);
        }
        self.end();
    }
}

#[test]
fn an_update_hands_the_conversation_to_the_product_without_disturbing_what_was_sent() {
    let artifact = ProductArtifact::require();
    let mut window = Window::new(&artifact, NewWindow::Reports);
    public_cold_cache::drive_update(&artifact, false, &mut window);
}

#[test]
fn an_update_from_an_older_catalog_has_one_tools_only_wire_boundary() {
    let artifact = ProductArtifact::require();
    let mut window = Window::new(&artifact, NewWindow::Reports);
    public_cold_cache::drive_update(&artifact, true, &mut window);
}

#[test]
#[ignore = "role: separate old-catalog ELF for the cold cache contract"]
fn cold_catalog_predecessor() {
    public_cold_cache::predecessor::run().unwrap();
}

// Given: a build whose new window ends without reporting
// When: the update runs against the running product
// Then: the new core is up and this window stays, offering to try again or to end the update
#[test]
fn a_new_window_that_does_not_report_leaves_this_window_and_offers_a_choice() {
    use product_exec::launch::{KEY_ENV, ProductLaunch};
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let provider = product_exec::wire::MockProvider::scripted(vec![]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let mut old = ProductLaunch::new(&artifact, &env).start().unwrap();
    let ready = old.wait_ready_event().unwrap();
    let mut window = Window::new(&artifact, NewWindow::Silent);
    window.run_update(&ready.socket, &env);
    old.process.wait_exit_event().unwrap();
    let successor = window.let_the_successor_start();
    window.until(|s| {
        matches!(&s.update.view, View::Flow(flow)
            if flow.choices.iter().any(|b| b.choice == Choice::EndUpdate))
    });
    assert!(
        !Window::succeeded(&window.shared.lock().unwrap()),
        "an update whose new window did not report is not a success"
    );
    assert!(
        !window.config_dir.join("update/last.json").exists(),
        "nothing is recorded for it"
    );
    window.send_choice(Choice::EndUpdate);
    window.until(|s| !s.update.running());
    end_child(successor);
    window.end();
    let _ = old.finish();
}

impl Window {
    fn send_choice(&self, choice: Choice) {
        let choices = self
            .shared
            .lock()
            .unwrap()
            .update
            .choices
            .clone()
            .expect("the update is waiting for a choice");
        choices.send(choice).unwrap();
    }
}

#[test]
#[ignore = "role: the reaper of one supervised family (product_exec::reaper)"]
fn f4p_family_reaper() {
    product_exec::reaper::run();
}

// Given: an update whose new window waits before it reports
// When: the successor core is up and the same target is built on it by another connection
// Then: that build has a link of its own, the update's link still names its build, and the
//       record the update leaves names the update's link
#[test]
fn a_build_made_while_the_new_window_starts_does_not_touch_the_updates_link() {
    use product_exec::launch::{KEY_ENV, ProductLaunch};
    use public_restart_product::connect;
    use workbench_client::restart::session::RestartAdmin;
    use workbench_protocol::{
        commands::{Command, CommandResult},
        handshake::LocalSurface,
        namespaces::lifecycle::{
            AdminId, LifecycleCommand, LifecycleResult,
            update::{PrepareUpdate, UpdateCommand},
        },
    };
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let provider = product_exec::wire::MockProvider::scripted(vec![]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let mut old = ProductLaunch::new(&artifact, &env).start().unwrap();
    let ready = old.wait_ready_event().unwrap();
    let mut window = Window::new(&artifact, NewWindow::Gated);
    window.run_update(&ready.socket, &env);
    old.process.wait_exit_event().unwrap();
    let links = env.config_dir().join("update/links");
    let own = || {
        let mut names: Vec<_> = std::fs::read_dir(&links)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        names.sort();
        names
    };
    let update_link = {
        let [link] = own().try_into().expect("the update's build has one link");
        link
    };
    let successor = window.let_the_successor_start();
    // The new window has not been started before the core answers: the core step is done.
    window.until(|s| {
        matches!(&s.update.view, View::Flow(flow)
            if matches!(flow.steps[1], gui::core_client::update::StepState::Done))
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let second = runtime.block_on(async {
        let client = connect(&ready.socket, "second-build", LocalSurface::Desktop).await;
        let epoch = RestartAdmin::new(&client)
            .status()
            .await
            .unwrap()
            .core_epoch;
        let reply = client
            .command(Command::Lifecycle(LifecycleCommand::Update(
                UpdateCommand::Prepare(PrepareUpdate {
                    target_id: AdminId::new("update").unwrap(),
                    expected_core_epoch: epoch,
                    operation_id: AdminId::new("second-build").unwrap(),
                }),
            )))
            .await
            .unwrap();
        let Some(CommandResult::Lifecycle(LifecycleResult::UpdatePrepared(prepared))) =
            reply.result.map(|r| *r)
        else {
            panic!("the second build was not prepared");
        };
        prepared.link.expect("the second build has a link")
    });
    let all = own();
    assert_eq!(all.len(), 2, "{all:?}");
    assert_ne!(Path::new(&second), update_link, "a build of its own");
    assert_eq!(
        std::fs::read_link(&update_link).unwrap(),
        window.build().root,
        "the update's link still names its build"
    );
    // The window may now report.
    std::fs::write(&window.build().gui_gate, "go\n").unwrap();
    window.until(Window::succeeded);
    let record = std::fs::read_to_string(env.config_dir().join("update/last.json")).unwrap();
    assert!(
        record.contains(&update_link.display().to_string()),
        "{record}"
    );
    assert!(!record.contains(&second), "{record}");
    assert_eq!(
        core_launcher::CrashBudget::recent_crashes(env.config_dir().as_path()).unwrap(),
        0,
        "the stop the update itself confirmed is no crash"
    );
    end_child(successor);
    if let Some(gui) = Build::pid(&window.build().gui_pid) {
        end_child(gui);
    }
    window.end();
    let _ = old.finish();
}
