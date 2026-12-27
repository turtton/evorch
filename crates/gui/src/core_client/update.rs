//! Update and restart from the window: build a new GUI output on the core host (Prepare),
//! stop the core cleanly, start the new core and the new window under the launch guard this
//! window holds, and close this window once the new one reports.
//!
//! * `hold` is what the update holds, shared with the window object.
//! * `stop` sends the clean stop and judges what it did.
//! * `flow` is the task that runs an update from the reserved guard to its end.
//! * `actor` is what the connection actor does for the Update tab.
//! * `handoff` is both ends of the new window's report.
//! * `panel` draws the Update tab.
//! * `install`, `preset` and `preset_form` register Nix flake targets; `notice` and
//!   `notice_view` tell an older build about the newer one (see `record`).
use core_launcher::update_paths::Entry;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use workbench_protocol::{
    namespaces::lifecycle::update::{SchemaUpgrade, UpdatePrepared},
    wire::InstanceEpoch,
};

pub(super) mod actor;
pub(super) mod flow;
pub mod handoff;
pub(super) mod hold;
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
pub use hold::ChildLog;
pub mod install;
pub mod notice;
pub mod notice_view;
pub(super) mod panel;
pub mod preset;
pub mod preset_form;
pub(super) mod record;
/// The new window's executable as the last Update recorded it.
#[cfg(feature = "test-support")]
pub fn recorded_new_window(config_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    record::read(config_dir).map(|record| record.to_exe)
}
pub(super) mod stop;

#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
mod tests;

/// The core's own numbers at the moment the person confirms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    /// Runs that are working (the core's `turns`).
    pub working: u32,
    /// Shell jobs that are running. A job belongs to a run, so this is not added to `working`.
    pub shell_jobs: u32,
    pub waiting: u32,
    pub others: u32,
}

/// A Prepare the core answered, with the entries it inspected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    pub target: String,
    pub epoch: InstanceEpoch,
    pub root: PathBuf,
    pub gui: Entry,
    pub core: Entry,
    pub link: Option<PathBuf>,
    pub schema_upgrade: Option<SchemaUpgrade>,
    pub hold: Duration,
    pub current: String,
    pub new_name: String,
}

impl Prepared {
    pub fn from_reply(reply: UpdatePrepared, current: String) -> Self {
        let entry = |p: workbench_protocol::namespaces::lifecycle::update::PreparedPath| Entry {
            path: PathBuf::from(p.path),
            identity: p.identity,
        };
        Self {
            target: reply.target_id.as_str().to_owned(),
            epoch: reply.core_epoch,
            new_name: display_name(Path::new(&reply.root)),
            root: PathBuf::from(reply.root),
            gui: entry(reply.gui),
            core: entry(reply.core),
            link: reply.link.map(PathBuf::from),
            schema_upgrade: reply.schema_upgrade,
            hold: Duration::from_secs(u64::from(reply.hold_secs)),
            current,
        }
    }
}

/// The name of a build for the screen: a store path without its hash, otherwise the last
/// component. The whole path is for the tooltip.
pub fn display_name(path: &Path) -> String {
    let store = Path::new("/nix/store");
    let component = match path.strip_prefix(store) {
        Ok(rest) => rest
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
        Err(_) => path.file_name().map(|n| n.to_string_lossy().into_owned()),
    }
    .unwrap_or_else(|| path.display().to_string());
    match component.split_once('-') {
        Some((hash, rest)) if path.starts_with(store) && hash.len() >= 16 => rest.to_owned(),
        _ => component,
    }
}

/// The build this window runs.
pub fn current_name() -> String {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map(|exe| {
            if exe.starts_with("/nix/store") {
                display_name(&exe)
            } else {
                exe.parent()
                    .map_or_else(|| display_name(&exe), display_name)
            }
        })
        .unwrap_or_else(|_| "this build".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Targets {
    pub epoch: InstanceEpoch,
    pub ids: Vec<String>,
}

/// What a click on the tab may ask the connection actor to do.
#[derive(Clone, Debug)]
pub enum UpdateAction {
    /// Read the update targets (and with them, whether the core offers Update).
    Targets,
    /// Add the target the preset describes to the config file.
    AddTarget {
        serial: u64,
        input: preset::NixFlake,
    },
    Build {
        target: String,
        serial: u64,
    },
    /// Drop the prepared build and its link.
    Discard,
    /// Read the counts the confirmation shows.
    Confirm {
        serial: u64,
    },
    /// Reserve the launch guard and stop the core, if what was confirmed still holds.
    Start {
        projection: u64,
        serial: u64,
        counts: Counts,
    },
}

/// A person's choice at a failure that holds the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    StartCurrent,
    Retry,
    /// Wait for the same thing again (the core to exit, or the new core to answer).
    WaitMore,
    EndUpdate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Running,
    Done,
    Warn,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Ok,
    Warn,
    Error,
    Spin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub tone: Tone,
    pub text: String,
    pub sub: Option<String>,
}

impl Line {
    pub fn new(tone: Tone, text: impl Into<String>) -> Self {
        Self {
            tone,
            text: text.into(),
            sub: None,
        }
    }

    pub fn detail(mut self, sub: impl Into<String>) -> Self {
        self.sub = Some(sub.into());
        self
    }
}

/// What the tab shows from the stop of the core to the end of the update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowView {
    pub steps: [StepState; 3],
    pub subs: [Option<String>; 3],
    pub lines: Vec<Line>,
    pub note: Option<&'static str>,
    /// The guard is held until this moment unless a choice is made.
    pub hold_until: Option<Instant>,
    /// The buttons, in order; the first is the primary one when `primary` is set.
    pub choices: Vec<Button>,
    pub primary: bool,
    /// Reconnect and Stop are unavailable while the update runs.
    pub busy: bool,
    /// The core is stopping: the Stop tab's text and "End natural wait" apply.
    pub stopping: bool,
    /// The update ended and this window is not connected: offer Reconnect.
    pub reconnect: bool,
    /// The core keeps running and nothing was replaced: offer Build.
    pub rebuild: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub choice: Choice,
    pub label: String,
    pub tip: Option<&'static str>,
}

impl FlowView {
    pub fn new() -> Self {
        Self {
            steps: [StepState::Running, StepState::Pending, StepState::Pending],
            subs: [None, None, None],
            lines: Vec::new(),
            note: None,
            hold_until: None,
            choices: Vec::new(),
            primary: false,
            busy: true,
            stopping: false,
            reconnect: false,
            rebuild: false,
        }
    }
}

impl Default for FlowView {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Default)]
pub enum View {
    #[default]
    Idle,
    Building {
        since: Option<Instant>,
    },
    Prepared(Box<Prepared>),
    Confirming {
        prepared: Box<Prepared>,
        counts: Option<Counts>,
    },
    Flow(Box<FlowView>),
}

/// The Update tab's state, in the window's shared state.
#[derive(Default)]
pub struct UpdateState {
    pub view: View,
    /// A failure to show above the target row (with "The core was not stopped.").
    pub error: Option<String>,
    /// What the last Targets read said; `None` before it.
    pub targets: Option<Targets>,
    /// The core answered the read as not offering Update.
    pub unavailable: bool,
    pub selected: Option<String>,
    /// The form that adds a target, while it is open, and whether its save is under way.
    pub add_form: Option<preset_form::PresetForm>,
    pub add_saving: bool,
    /// A newer build an Update left, found when the window started.
    pub notice: Option<notice_view::NoticeState>,
    /// Counts the connections the state belongs to. A result of an older one is dropped.
    pub serial: u64,
    /// The serial for which Targets was asked.
    pub targets_asked: Option<u64>,
    pub slot: Arc<hold::Slot>,
    pub choices: Option<tokio::sync::mpsc::UnboundedSender<Choice>>,
    pub handoff: Option<handoff::Expect>,
    /// The operation id of the stop this window sent for the update that is under way or last
    /// ran: the core's audit and clean-stop records are keyed by it.
    pub stop_operation: Option<String>,
    /// The watch of the update's own stop and the epoch it was sent for, so that a follow-up
    /// (End natural wait) can be sent on the same connection (see `clean_stop::Requests`).
    pub primary: Option<(
        tokio::sync::watch::Receiver<workbench_client::StopUpdate>,
        InstanceEpoch,
    )>,
    /// The new window took over: this one closes without the close question.
    pub close_window: bool,
}

impl UpdateState {
    /// An update that holds the guard is under way (or waiting for a choice).
    pub fn running(&self) -> bool {
        matches!(self.view, View::Flow(_)) && self.choices.is_some()
    }

    /// The tab shows a busy marker.
    pub fn busy(&self) -> bool {
        match &self.view {
            View::Building { .. } => true,
            View::Flow(flow) => flow.busy,
            _ => false,
        }
    }

    /// A new connection: what belonged to the old one is gone. An update that holds the guard
    /// goes on across it.
    pub fn new_connection(&mut self) -> u64 {
        self.serial += 1;
        self.targets_asked = None;
        // An update that is still under way goes on across the connection; one that ended (its
        // choices are gone) leaves nothing to show on the new one.
        if !self.running() {
            self.view = View::Idle;
            self.primary = None;
        }
        self.serial
    }

    /// The connection ended. Returns the link of a prepared build that is dropped with it.
    pub fn connection_ended(&mut self) -> Option<PathBuf> {
        // A save that was under way ends with the connection; the targets are read again on the
        // next one, which shows whether it went through.
        self.add_saving = false;
        match std::mem::take(&mut self.view) {
            View::Prepared(prepared) | View::Confirming { prepared, .. } => prepared.link,
            View::Flow(flow) => {
                self.view = View::Flow(flow);
                None
            }
            View::Building { .. } | View::Idle => None,
        }
    }
}
