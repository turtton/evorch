//! Platforms without the GUI-owned offline renderer: every open ends at once
//! as unavailable, so the Browser pane shows its reason and the HTML source.
//! The types mirror `local_preview`'s, so most of them are never built here.
#![allow(dead_code)]

use std::{path::PathBuf, sync::Arc, thread::JoinHandle};

use renderer_ipc::{Notices, ReceivedFrame, Viewport};

use super::features::browser::{input::Input, preview::InspectKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Scope {
    pub connection: u64,
    pub selection: u64,
}

/// What `snapshot_room` found (always `Lost` here: nothing can be started).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum SnapshotRoom {
    Free,
    Wait,
    Lost,
}

/// What `pane_room` found (always `Free` here, so that `open` says why nothing runs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum PaneRoom {
    Free,
    Closing,
    Full,
}

pub(super) struct Open {
    pub html: Vec<u8>,
    pub viewport: Viewport,
    pub frame_rate: u8,
    pub timeout_ms: u32,
}

#[derive(Clone, Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("Offline preview unavailable: {0}")]
    Start(Arc<str>),
    #[error("Offline renderer cleanup could not be confirmed: {0}")]
    CleanupUnconfirmed(Arc<str>),
    #[error("Offline preview was cancelled")]
    Cancelled,
    #[error("All {} offline preview tabs are in use", renderer_ipc::MAX_TABS)]
    Full,
    #[error("The offline renderer is busy with an Open or another snapshot")]
    Busy,
    #[error("The card snapshot gave way to an Open")]
    Superseded,
    #[error("The offline renderer tab ended: {0:?}")]
    Gone(renderer_ipc::TabGoneReason),
    #[error(transparent)]
    Ipc(#[from] renderer_ipc::ClientError),
}

#[derive(Clone, Debug)]
pub(super) enum Status {
    Opening,
    Ready(Viewport),
    Ended(Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Capture { timeout_ms: u32 },
    Notices,
    Inspect(InspectKind),
}

pub(super) enum ActionResult {
    Capture(Vec<u8>),
    Notices(Notices),
    Inspect(InspectKind, serde_json::Value),
}

/// Never constructed: `LocalPreview::open` always refuses.
pub(super) struct Tab(std::convert::Infallible);

impl Tab {
    pub fn status(&self) -> Status {
        match self.0 {}
    }
    pub fn take_frame(&self) -> Option<Arc<ReceivedFrame>> {
        match self.0 {}
    }
    pub fn take_clipboard(&self) -> Option<String> {
        match self.0 {}
    }
    pub fn set_visible(&self, _visible: bool) {
        match self.0 {}
    }
    pub fn resize(&self, _viewport: Viewport) {
        match self.0 {}
    }
    pub fn input(&self, _input: Input) {
        match self.0 {}
    }
    pub fn request(&self, _action: Action) -> bool {
        match self.0 {}
    }
    pub fn take_result(&self) -> Option<Result<ActionResult, Error>> {
        match self.0 {}
    }
}

pub(super) struct LocalPreview;

impl LocalPreview {
    pub fn new(_config_dir: PathBuf, _wake: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        Ok(Self)
    }

    pub fn set_scope(&self, _scope: Option<Scope>) {}

    pub fn set_foreground(&self, _scope: Scope, _wanted: bool) {}

    pub fn open(&self, _scope: Scope, _open: Open) -> Result<Tab, Error> {
        Err(Error::Start(
            "the offline renderer is only available on Linux".into(),
        ))
    }

    pub fn pane_room(&self, _scope: Scope) -> PaneRoom {
        PaneRoom::Free
    }

    pub fn snapshot_room(&self, _scope: Scope) -> SnapshotRoom {
        SnapshotRoom::Lost
    }

    pub fn open_snapshot(&self, _scope: Scope, _html: Vec<u8>) -> Result<Tab, Error> {
        Err(Error::Start(
            "the offline renderer is only available on Linux".into(),
        ))
    }

    pub fn shutdown(self) -> JoinHandle<()> {
        std::thread::spawn(|| {})
    }
}
