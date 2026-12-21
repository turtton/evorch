//! "Open in default app": a verified page of the conversation handed to the system's own
//! program for HTML, on a person's explicit request (ADR 0034).
//!
//! What this does is done when the system has *accepted* the page. It is not followed after
//! that: what the system opens it with, and whether it does, is the system's.
//!
//! ## Where a request can still be taken back
//!
//! A request is [`Waiting`](Stage::Waiting) for the connection's reader and then
//! [`Reading`](Stage::Reading) the verified page. Only one request is in these stages at a
//! time, and a new snapshot, a disconnect or another selection ends it (once, with a note for
//! the status line). The completion of the read is delivered by the connection actor under the
//! window's lock, so all it does is give the bytes to the worker's queue: no file is touched
//! there. That hand-over is the point of no return; from then on nothing is taken back or sent
//! again.
//!
//! ## The worker
//!
//! One thread, started with the first request, owns a current-thread runtime and the session
//! bus connection (they live and end together; ashpd's shared connection is not used). It
//! takes a request off a bounded queue, writes the page to a private temporary file, opens that
//! file again for reading, checks that what it opened is the file it wrote, and gives the
//! descriptor to the portal's `OpenURI.OpenFile`. The portal's reply to the call is the
//! system's acceptance. A failure at any step, and a full or closed queue, is said once in the
//! status line ([`External::take_notice`]); a request that was accepted is never reported on.
//! The temporary file is not removed (it may be what the program opened).
use std::{
    collections::VecDeque,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
};

use workbench_protocol::namespaces::artifacts::ArtifactRef;

use crate::core_client::{
    connection::html_artifact::{HtmlReadError, HtmlReadScope},
    transcript::artifacts::OpenArtifact,
};

#[cfg(windows)]
use renderer_ipc::windows::ExternalPage as OwnedFd;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
mod portal;
#[cfg(windows)]
#[path = "external/windows.rs"]
mod portal;
#[cfg(all(test, unix))]
mod tests;

/// The requests that may wait for the worker, besides the one it is busy with. Each holds a
/// page of at most 8 MiB.
pub(super) const QUEUE_CAPACITY: usize = 2;
/// The notes that wait for the status line; the oldest are dropped past this.
const MAX_NOTICES: usize = 16;
/// The longest a page's title is, in the words of a note.
const MAX_TITLE_CHARS: usize = 48;

const BUSY: &str =
    "Another page is still being prepared for the default app. Try again in a moment.";
const OFFLINE: &str = "Not connected to the core, so the page cannot be opened in the default app.";
const QUEUE_FULL: &str = "Pages are still being handed to the default app. Try again in a moment.";

/// Where a request is before it is handed to the worker.
#[derive(Debug)]
enum Stage {
    Idle,
    /// Accepted; the connection's reader is not free yet.
    Waiting {
        open: OpenArtifact,
    },
    /// The connection is reading and verifying the page.
    Reading {
        open: OpenArtifact,
        scope: HtmlReadScope,
    },
}

type ReadResult = Result<(ArtifactRef, Vec<u8>), HtmlReadError>;

/// What the worker is given: a verified page.
pub(super) struct Job {
    pub html: Vec<u8>,
    pub title: String,
}

/// What the system is asked through. The product's is the desktop portal; a test plays it.
pub(super) trait Portal {
    /// Gives the system a file to open (read-only, already checked). `Ok` is the system's
    /// acceptance.
    fn open_file(
        &mut self,
        file: OwnedFd,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>>;
}

/// Makes the worker's portal, on its thread (the connection is made inside its runtime).
pub(super) type MakePortal = Box<dyn FnOnce() -> Box<dyn Portal> + Send>;

/// Notes for the status line, from the window's own threads and the worker's.
#[derive(Clone, Default)]
pub(super) struct Inbox(Arc<Mutex<VecDeque<String>>>);

impl Inbox {
    fn push(&self, note: String) {
        let mut notes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if notes.len() >= MAX_NOTICES {
            notes.pop_front();
        }
        notes.push_back(note);
    }

    fn pop(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    fn is_empty(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

pub(super) struct External {
    stage: Stage,
    queue: Option<tokio::sync::mpsc::Sender<Job>>,
    notices: Inbox,
    /// Wakes the window when the worker has something to say.
    window: Option<egui::Context>,
    /// Where the temporary files are made; the system's when `None`.
    dir: Option<PathBuf>,
    make_portal: Option<MakePortal>,
}

impl Default for External {
    fn default() -> Self {
        Self {
            stage: Stage::Idle,
            queue: None,
            notices: Inbox::default(),
            window: None,
            dir: None,
            make_portal: Some(Box::new(portal::system)),
        }
    }
}

/// A title as one short line for a note.
fn short(title: &str) -> String {
    let line: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = line.trim();
    if line.chars().count() > MAX_TITLE_CHARS {
        let cut: String = line.chars().take(MAX_TITLE_CHARS).collect();
        format!("\u{201c}{}…\u{201d}", cut.trim_end())
    } else {
        format!("\u{201c}{line}\u{201d}")
    }
}

impl External {
    /// Accepts a request, or says why not. Everything accepted ends in a hand-over to the
    /// worker or in a note.
    pub fn request(
        &mut self,
        open: OpenArtifact,
        online: bool,
        window: &egui::Context,
    ) -> Result<(), String> {
        if !online {
            return Err(OFFLINE.to_owned());
        }
        if !matches!(self.stage, Stage::Idle) {
            return Err(BUSY.to_owned());
        }
        self.window = Some(window.clone());
        self.stage = Stage::Waiting { open };
        Ok(())
    }

    /// The request that waits for the reader, to be read now.
    pub fn waiting(&self) -> Option<&OpenArtifact> {
        match &self.stage {
            Stage::Waiting { open } => Some(open),
            _ => None,
        }
    }

    /// The read of the waiting request began as `scope`.
    pub fn reading(&mut self, scope: HtmlReadScope) {
        if let Stage::Waiting { open } = std::mem::replace(&mut self.stage, Stage::Idle) {
            self.stage = Stage::Reading { open, scope };
        }
    }

    /// Ends what has not been handed over yet, with a note when there was something.
    pub fn overtaken(&mut self) {
        let (Stage::Waiting { open } | Stage::Reading { open, .. }) =
            std::mem::replace(&mut self.stage, Stage::Idle)
        else {
            return;
        };
        self.notices.push(format!(
            "{} was not opened in the default app: the connection or the conversation changed.",
            short(&open.title)
        ));
    }

    /// The read of `scope` came back. The page is handed to the worker only if this is the read
    /// the request waits for, and is what it asked for; anything else is dropped.
    pub fn read(&mut self, scope: HtmlReadScope, result: ReadResult) {
        if !matches!(&self.stage, Stage::Reading { scope: waiting, .. } if *waiting == scope) {
            return;
        }
        let Stage::Reading { open, .. } = std::mem::replace(&mut self.stage, Stage::Idle) else {
            return;
        };
        let title = short(&open.title);
        match result {
            Ok((artifact, html)) if artifact == open.reference => {
                self.hand_over(Job {
                    html,
                    title: open.title,
                });
            }
            Ok(_) => self.notices.push(format!(
                "Could not open {title} in the default app: unexpected reply from the core."
            )),
            Err(error) => self.notices.push(format!(
                "Could not read {title} for the default app: {error}"
            )),
        }
    }

    /// The point of no return: the worker has the page, or the page is dropped and said so.
    fn hand_over(&mut self, job: Job) {
        let title = short(&job.title);
        if self.queue.is_none() {
            match self.start_worker() {
                Ok(queue) => self.queue = Some(queue),
                Err(error) => {
                    self.notices.push(format!(
                        "Could not open {title} in the default app: {error}"
                    ));
                    return;
                }
            }
        }
        let Some(queue) = &self.queue else { return };
        match queue.try_send(job) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                self.notices.push(format!("{QUEUE_FULL} ({title})"));
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                // The worker is gone: the next request starts another.
                self.queue = None;
                self.notices.push(format!(
                    "Could not open {title} in the default app: the helper ended."
                ));
            }
        }
    }

    fn start_worker(&mut self) -> Result<tokio::sync::mpsc::Sender<Job>, String> {
        let make = self
            .make_portal
            .take()
            .unwrap_or_else(|| Box::new(portal::system));
        let (queue, mut jobs) = tokio::sync::mpsc::channel::<Job>(QUEUE_CAPACITY);
        let (notices, window, dir) = (self.notices.clone(), self.window.clone(), self.dir.clone());
        let say = move |note: String| {
            notices.push(note);
            if let Some(window) = &window {
                window.request_repaint();
            }
        };
        std::thread::Builder::new()
            .name("evorch-open-default-app".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        say(format!("Could not start the default-app helper: {error}"));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let mut portal = make();
                    let dir = dir.unwrap_or_else(std::env::temp_dir);
                    while let Some(job) = jobs.recv().await {
                        let title = short(&job.title);
                        let file = match portal::prepare(&dir, &job.html) {
                            Ok(file) => file,
                            Err(error) => {
                                say(format!(
                                    "Could not prepare {title} for the default app: {error}"
                                ));
                                continue;
                            }
                        };
                        drop(job);
                        if let Err(error) = portal.open_file(file).await {
                            say(format!("The system did not open {title}: {error}"));
                        }
                    }
                    // The queue is closed: the portal (and its connection) ends here, before
                    // the runtime does.
                    drop(portal);
                });
            })
            .map_err(|error| format!("could not start the helper: {error}"))?;
        Ok(queue)
    }

    /// The next note for the status line, and whether more wait.
    pub fn take_notice(&mut self) -> Option<(String, bool)> {
        let note = self.notices.pop()?;
        Some((note, !self.notices.is_empty()))
    }
}

impl super::BrowserFeature {
    /// A person asked for `open` in the default app. Declined, with the words for the status
    /// line, when this window is not connected or is still busy with an earlier request.
    pub(in crate::core_client) fn request_external(
        &mut self,
        open: OpenArtifact,
        window: &egui::Context,
    ) -> Result<(), String> {
        self.external.request(open, self.online, window)
    }

    /// Starts the read of the page that waits for the reader, as soon as the reader is free. The
    /// read is the one every Open makes: verified against the artifact's digest.
    pub(in crate::core_client) fn drive_external(&mut self, ctx: &mut super::FeatureContext<'_>) {
        let Some(artifact) = self.external.waiting().map(|open| open.reference.clone()) else {
            return;
        };
        if self.reading.is_some() || !self.online || !ctx.connected() {
            return;
        }
        self.next_read += 1;
        let scope = HtmlReadScope {
            connection: self.connection,
            selection: self.selection,
            tab: self.next_read,
            kind: super::HtmlReadKind::PaneOpen,
        };
        self.reading = Some(super::Reading {
            target: super::ReadTarget::External,
            scope,
        });
        self.external.reading(scope);
        ctx.read_html(scope, artifact);
    }

    /// The next thing to say in the status line about a request, and whether more wait.
    pub(in crate::core_client) fn take_external_notice(&mut self) -> Option<(String, bool)> {
        self.external.take_notice()
    }
}

#[cfg(all(test, target_os = "linux"))]
impl super::BrowserFeature {
    /// Plays the system for the window's tests: the pages the worker hands over are read from the
    /// descriptor and sent to the returned receiver, one text per page; the files are made in
    /// `dir`.
    pub(in crate::core_client) fn use_test_portal(
        &mut self,
        dir: &std::path::Path,
    ) -> std::sync::mpsc::Receiver<String> {
        struct Recorder(std::sync::mpsc::Sender<String>);
        impl Portal for Recorder {
            fn open_file(
                &mut self,
                file: OwnedFd,
            ) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
                Box::pin(async move {
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut std::fs::File::from(file), &mut text)
                        .map_err(|error| error.to_string())?;
                    self.0.send(text).map_err(|error| error.to_string())
                })
            }
        }
        let (sent, pages) = std::sync::mpsc::channel();
        self.external.dir = Some(dir.to_owned());
        self.external.make_portal = Some(Box::new(move || Box::new(Recorder(sent))));
        pages
    }
}
