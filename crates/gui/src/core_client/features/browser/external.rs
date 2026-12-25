//! "Open in default app": a verified page or image (PNG, JPEG, GIF, WebP) of the conversation
//! handed to the system's own program for it, on a person's explicit request (ADR 0034).
//!
//! What this does is done when the system has *accepted* the file. It is not followed after
//! that: what the system opens it with, and whether it does, is the system's.
//!
//! ## Where a request can still be taken back
//!
//! A request is [`Waiting`](Stage::Waiting) for the connection and then reading the verified
//! content: a page through the connection's page reader ([`Reading`](Stage::Reading)), an
//! image through the data plane by reference ([`Receiving`](Stage::Receiving), the same read
//! the View pane makes). Only one request is in these stages at a time, and a new snapshot, a
//! disconnect or another selection ends it (once, with a note for the status line). An image is
//! handed over only when its digest, length, declared type and the signature of its bytes all
//! agree; its file's extension comes from that verified type, never from what was declared.
//! The completion of the read is delivered by the connection actor under the window's lock,
//! so all it does there is record it: the bytes are taken, checked and given to the worker's
//! queue on the GUI thread, and no file is touched there. That hand-over is the point of no
//! return; from then on nothing is taken back or sent again.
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
    os::fd::OwnedFd,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
};

use workbench_protocol::namespaces::{artifacts::ArtifactRef, browser::data::MediaType};

use super::{observation, view_image};
use crate::core_client::{
    connection::html_artifact::{HtmlReadError, HtmlReadScope},
    features::{
        artifacts::{image::signature_matches, problem::Problem},
        data::{DataNotice, DataPayload, DataSource},
    },
    transcript::artifacts::OpenArtifact,
};

mod portal;
#[cfg(test)]
mod tests;

/// The first tag of the data requests this makes for images; they run up to the observation's
/// ([`observation::TAG_BASE`]). The View pane's image tabs count up from 1, so the three owners
/// of a tag in the Browser feature never meet.
pub(super) const TAG_BASE: u64 = 1 << 62;

/// Whether `tag` is one of this module's data requests.
pub(super) fn owns_tag(tag: u64) -> bool {
    tag >= TAG_BASE && !observation::owns_tag(tag)
}

/// The requests that may wait for the worker, besides the one it is busy with. Each holds a
/// page or an image of at most 8 MiB.
pub(super) const QUEUE_CAPACITY: usize = 2;
/// The notes that wait for the status line; the oldest are dropped past this.
const MAX_NOTICES: usize = 16;
/// The longest a page's title is, in the words of a note.
const MAX_TITLE_CHARS: usize = 48;

const BUSY: &str =
    "Another artifact is still being prepared for the default app. Try again in a moment.";
const OFFLINE: &str = "Not connected to the core, so it cannot be opened in the default app.";
const QUEUE_FULL: &str =
    "Artifacts are still being handed to the default app. Try again in a moment.";
const UNSUPPORTED: &str =
    "Only pages and PNG, JPEG, GIF or WebP images can be opened in the default app.";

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
    /// The image is being received on the data request `tag`.
    Receiving {
        open: OpenArtifact,
        tag: u64,
    },
}

type ReadResult = Result<(ArtifactRef, Vec<u8>), HtmlReadError>;

/// What the worker is given: a verified page or image, and the extension of its file.
pub(super) struct Job {
    pub bytes: Vec<u8>,
    pub title: String,
    pub suffix: &'static str,
}

/// The extension of the file of a verified image, by its type.
fn suffix_of(media: MediaType) -> &'static str {
    match media {
        MediaType::Png => ".png",
        MediaType::Jpeg => ".jpg",
        MediaType::Gif => ".gif",
        MediaType::Webp => ".webp",
    }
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
    /// The tag of the last data request made for an image; never used again.
    next_tag: u64,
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
            next_tag: TAG_BASE,
        }
    }
}

/// Why an image could not be read, in the words of a note.
fn reason(problem: &Problem) -> String {
    match problem {
        Problem::DigestMismatch => "the content does not match the artifact's digest.".to_owned(),
        Problem::Busy(_) => "the core is busy. Try again in a moment.".to_owned(),
        Problem::Gone => "the artifact is no longer available.".to_owned(),
        Problem::Denied => "this connection may not read artifact content.".to_owned(),
        Problem::Disconnected => "the connection ended.".to_owned(),
        Problem::TooLarge(why) => format!("it is too large ({why})."),
        Problem::Unsupported(kind) => format!("unsupported media type ({kind})."),
        Problem::Other(message) => message.clone(),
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
        if !open.is_page() && MediaType::from_mime(&open.media_type).is_none() {
            return Err(UNSUPPORTED.to_owned());
        }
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

    /// The data request `tag` was started for the waiting image.
    pub fn receiving(&mut self, tag: u64) {
        if let Stage::Waiting { open } = std::mem::replace(&mut self.stage, Stage::Idle) {
            self.stage = Stage::Receiving { open, tag };
        }
    }

    /// The data request of the image being received.
    pub fn receiving_tag(&self) -> Option<u64> {
        match &self.stage {
            Stage::Receiving { tag, .. } => Some(*tag),
            _ => None,
        }
    }

    /// A tag for a new data request: above every one used before, below the observation's.
    pub fn next_tag(&mut self) -> u64 {
        self.next_tag += 1;
        debug_assert!(self.next_tag < observation::TAG_BASE);
        self.next_tag
    }

    /// Ends what has not been handed over yet, with a note when there was something. Gives the
    /// tag of the data request that was in flight, for the caller to cancel when it may.
    pub fn overtaken(&mut self) -> Option<u64> {
        let (Stage::Waiting { open } | Stage::Reading { open, .. } | Stage::Receiving { open, .. }) =
            &self.stage
        else {
            return None;
        };
        let note = format!(
            "{} was not opened in the default app: the connection or the conversation changed.",
            short(&open.title)
        );
        let tag = self.receiving_tag();
        self.stage = Stage::Idle;
        self.notices.push(note);
        tag
    }

    /// The signal of the data request `tag`: recorded only (the connection actor calls this under
    /// the window's lock); the bytes are taken by the next pass. True when the tag is the one
    /// the image waits for.
    pub fn notice(&mut self, tag: u64, notice: &DataNotice) -> bool {
        if self.receiving_tag() != Some(tag) {
            return false;
        }
        let problem = match notice {
            DataNotice::Started | DataNotice::Ready | DataNotice::Completed => {
                if let Some(window) = &self.window {
                    window.request_repaint();
                }
                return true;
            }
            DataNotice::Cancelled => Problem::Disconnected,
            DataNotice::Failed(error) => Problem::from_error(error),
        };
        self.fail(&problem);
        true
    }

    /// Ends the image being received with a note of `problem`.
    fn fail(&mut self, problem: &Problem) {
        if let Stage::Receiving { open, .. } = std::mem::replace(&mut self.stage, Stage::Idle) {
            self.notices.push(format!(
                "Could not read {} for the default app: {}",
                short(&open.title),
                reason(problem)
            ));
        }
    }

    /// What arrived on the data request `tag`. It is handed to the worker only if this is the
    /// request the image waits for and the bytes are what it asked for (digest, length, declared
    /// type, and the signature of that type); anything else is dropped.
    pub fn blob(&mut self, tag: u64, payload: DataPayload) {
        if self.receiving_tag() != Some(tag) {
            return;
        }
        let Stage::Receiving { open, .. } = std::mem::replace(&mut self.stage, Stage::Idle) else {
            return;
        };
        let title = short(&open.title);
        match view_image::verified_image(payload, &open) {
            Ok((bytes, media)) if signature_matches(&bytes, media) => {
                self.hand_over(Job {
                    bytes,
                    title: open.title,
                    suffix: suffix_of(media),
                });
            }
            Ok((_, media)) => self.notices.push(format!(
                "{title} was not opened in the default app: it is not {}.",
                media.mime()
            )),
            Err(problem) => self.notices.push(format!(
                "Could not read {title} for the default app: {}",
                reason(&problem)
            )),
        }
    }

    /// Says why a request made from the View pane was not taken up, in the status line.
    pub fn decline(&mut self, why: String, window: &egui::Context) {
        self.notices.push(why);
        window.request_repaint();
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
                    bytes: html,
                    title: open.title,
                    suffix: ".html",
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

    /// The point of no return: the worker has the file's content, or it is dropped and said so.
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
                        let file = match portal::prepare(&dir, &job.bytes, job.suffix) {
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

    /// A person pressed "Open in default app" in the View pane: the same request as a card's,
    /// and a refusal is said in the status line the way the card's is.
    pub(super) fn request_external_here(&mut self, open: OpenArtifact, window: &egui::Context) {
        if let Err(why) = self.external.request(open, self.online, window) {
            self.external.decline(why, window);
        }
    }

    /// Takes the image that arrived, or starts the read of the request that waits. A page waits
    /// for the connection's page reader and is read as every Open reads it; an image is read by
    /// reference through the data plane (a person's request is not held back with the reads the
    /// pane makes on its own), and its slot is released as soon as its bytes are taken.
    pub(in crate::core_client) fn drive_external(&mut self, ctx: &mut super::FeatureContext<'_>) {
        if let Some(tag) = self.external.receiving_tag() {
            if let Some(payload) = ctx.take_data(tag) {
                ctx.cancel_data(tag);
                self.external.blob(tag, payload);
            }
            return;
        }
        let Some(open) = self.external.waiting().cloned() else {
            return;
        };
        if !self.online || !ctx.connected() {
            return;
        }
        if !open.is_page() {
            let tag = self.external.next_tag();
            ctx.start_data(tag, DataSource::Artifact(open.reference));
            self.external.receiving(tag);
            return;
        }
        if self.reading.is_some() {
            return;
        }
        let artifact = open.reference;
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
    /// Plays the system for the window's tests: the files the worker hands over are read from
    /// the descriptor and sent to the returned receiver, the bytes of each; the files are made
    /// in `dir`.
    pub(in crate::core_client) fn use_test_portal(
        &mut self,
        dir: &std::path::Path,
    ) -> std::sync::mpsc::Receiver<Vec<u8>> {
        struct Recorder(std::sync::mpsc::Sender<Vec<u8>>);
        impl Portal for Recorder {
            fn open_file(
                &mut self,
                file: OwnedFd,
            ) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
                Box::pin(async move {
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(&mut std::fs::File::from(file), &mut bytes)
                        .map_err(|error| error.to_string())?;
                    self.0.send(bytes).map_err(|error| error.to_string())
                })
            }
        }
        let (sent, files) = std::sync::mpsc::channel();
        self.external.dir = Some(dir.to_owned());
        self.external.make_portal = Some(Box::new(move || Box::new(Recorder(sent))));
        files
    }
}
