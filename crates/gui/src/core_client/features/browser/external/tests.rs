//! The default-app request without a window or a core: the worker is played by a fake portal
//! that reports what it was given, and every wait is on a signal of the thing waited for.
use std::{
    fs,
    io::Read,
    os::{fd::OwnedFd, unix::fs::MetadataExt, unix::fs::PermissionsExt},
    sync::mpsc,
};

#[cfg(not(target_vendor = "apple"))]
use rustix::fs::{FileType, Mode};
use rustix::fs::{OFlags, fcntl_getfl};
use workbench_protocol::{
    errors::ErrorCode,
    ids::{ProjectId, ThreadId},
    namespaces::browser::data::{BlobSource, BlobStart},
};

use crate::core_client::features::{FeatureError, data::Blob};

use super::*;
use crate::core_client::connection::html_artifact::HtmlReadKind;

fn open_of(n: u64) -> OpenArtifact {
    OpenArtifact {
        reference: ArtifactRef {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            artifact_id: format!("artifact-{n:032x}"),
            digest: "a".repeat(64),
        },
        title: format!("page {n}"),
        media_type: "text/html".to_owned(),
    }
}

fn scope(tab: u64) -> HtmlReadScope {
    HtmlReadScope {
        connection: 1,
        selection: 1,
        tab,
        kind: HtmlReadKind::PaneOpen,
    }
}

/// What the fake portal was given.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    bytes: Vec<u8>,
    read_only: bool,
}

impl Seen {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

struct Fake {
    seen: mpsc::Sender<Seen>,
    /// Every call waits for a token from here while it is set.
    gate: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
    gone: mpsc::Sender<()>,
}

impl Portal for Fake {
    fn open_file(
        &mut self,
        file: OwnedFd,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(async move {
            let read_only = !fcntl_getfl(&file)
                .unwrap()
                .intersects(OFlags::WRONLY | OFlags::RDWR | OFlags::NONBLOCK);
            let mut bytes = Vec::new();
            fs::File::from(file).read_to_end(&mut bytes).unwrap();
            let refuse = bytes.windows(6).any(|window| window == b"refuse");
            self.seen.send(Seen { bytes, read_only }).unwrap();
            if let Some(gate) = &mut self.gate {
                gate.recv().await;
            }
            if refuse {
                Err("refused by the system".to_owned())
            } else {
                Ok(())
            }
        })
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.gone.send(());
    }
}

struct Rig {
    external: External,
    seen: mpsc::Receiver<Seen>,
    release: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    gone: mpsc::Receiver<()>,
    woken: mpsc::Receiver<()>,
    window: egui::Context,
    dir: tempfile::TempDir,
    tab: u64,
}

impl Rig {
    fn new(gated: bool) -> Self {
        let (seen_tx, seen) = mpsc::channel();
        let (gone_tx, gone) = mpsc::channel();
        let (release, gate) = if gated {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (woken_tx, woken) = mpsc::channel();
        let window = egui::Context::default();
        let woken_tx = std::sync::Mutex::new(woken_tx);
        window.set_request_repaint_callback(move |_| {
            let _ = woken_tx.lock().unwrap().send(());
        });
        let dir = tempfile::tempdir().unwrap();
        let external = External {
            dir: Some(dir.path().to_owned()),
            make_portal: Some(Box::new(move || {
                Box::new(Fake {
                    seen: seen_tx,
                    gate,
                    gone: gone_tx,
                })
            })),
            ..External::default()
        };
        Self {
            external,
            seen,
            release,
            gone,
            woken,
            window,
            dir,
            tab: 0,
        }
    }

    /// A request that is read and comes back with `html`.
    fn give(&mut self, html: &str) {
        let n = self.tab + 1;
        let open = open_of(n);
        self.external
            .request(open.clone(), true, &self.window)
            .unwrap();
        self.start_reading();
        self.external.read(
            scope(self.tab),
            Ok((open.reference, html.as_bytes().to_vec())),
        );
    }

    /// The waiting request begins its read (as the Browser's drive does).
    fn start_reading(&mut self) -> HtmlReadScope {
        self.tab += 1;
        let scope = scope(self.tab);
        assert!(self.external.waiting().is_some());
        self.external.reading(scope);
        scope
    }

    fn next_note(&mut self) -> String {
        loop {
            if let Some((note, _)) = self.external.take_notice() {
                return note;
            }
            self.woken.recv().unwrap();
        }
    }

    fn notes(&mut self) -> Vec<String> {
        std::iter::from_fn(|| self.external.take_notice().map(|(note, _)| note)).collect()
    }
}

// Given: a page that was read and verified
// Then: the system is given a read-only descriptor of a file that holds exactly the page, and
//       the second page goes through the same worker and portal
#[test]
fn a_verified_page_reaches_the_portal_and_the_worker_serves_the_next_one() {
    let mut rig = Rig::new(false);
    rig.give("<p>one</p>");
    assert_eq!(
        rig.seen.recv().unwrap(),
        Seen {
            bytes: b"<p>one</p>".to_vec(),
            read_only: true
        }
    );
    rig.give("<p>two</p>");
    assert_eq!(rig.seen.recv().unwrap().text(), "<p>two</p>");
    assert!(rig.notes().is_empty());
    let kept = fs::read_dir(rig.dir.path()).unwrap().count();
    assert_eq!(kept, 2, "the temporary files are not removed");
    drop(rig.external);
    rig.gone.recv().unwrap();
}

// Given: a worker with a portal that refuses
// Then: the refusal is said once, and the next page is still handled
#[test]
fn a_refusal_is_said_once() {
    let mut rig = Rig::new(false);
    rig.give("refuse");
    rig.seen.recv().unwrap();
    let note = rig.next_note();
    assert!(note.contains("refused by the system"), "{note}");
    assert!(note.contains("page 1"), "{note}");
    rig.give("fine");
    assert_eq!(rig.seen.recv().unwrap().text(), "fine");
    assert!(rig.notes().is_empty());
}

// Given: a request that is waiting for the reader, or being read
// Then: another is declined with its words, and nothing is lost
#[test]
fn only_one_request_is_before_the_hand_over_at_a_time() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    rig.external.request(open_of(1), true, &ctx).unwrap();
    assert!(rig.external.request(open_of(2), true, &ctx).is_err());
    let scope = rig.start_reading();
    assert!(rig.external.request(open_of(2), true, &ctx).is_err());
    rig.external
        .read(scope, Ok((open_of(1).reference, b"<p>1</p>".to_vec())));
    assert_eq!(rig.seen.recv().unwrap().text(), "<p>1</p>");
    // The hand-over freed the place at once, whatever the worker does with the page.
    rig.external.request(open_of(2), true, &ctx).unwrap();
    assert!(rig.notes().is_empty());
}

// Given: a window that is not connected
// Then: the request is declined and nothing waits
#[test]
fn a_request_needs_the_connection() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    assert!(rig.external.request(open_of(1), false, &ctx).is_err());
    assert!(rig.external.waiting().is_none());
}

// Given: a request that waits, or is being read, when the session, the connection or the
//        conversation changes
// Then: it ends with one note, and the page that arrives later is not handed over
#[test]
fn an_overtaken_request_is_said_once_and_its_late_page_is_dropped() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    rig.external.request(open_of(1), true, &ctx).unwrap();
    rig.external.overtaken();
    rig.external.overtaken();
    assert_eq!(rig.notes().len(), 1);
    rig.external.request(open_of(2), true, &ctx).unwrap();
    let late = rig.start_reading();
    rig.external.overtaken();
    assert_eq!(rig.notes().len(), 1);
    rig.external
        .read(late, Ok((open_of(2).reference, b"late".to_vec())));
    assert!(rig.notes().is_empty());
    // What the portal is first given afterwards is the next page, not the late one.
    rig.give("next");
    assert_eq!(rig.seen.recv().unwrap().text(), "next");
}

// Given: a page that is not the one asked for, and a read that failed
// Then: each is said once and nothing is handed over
#[test]
fn a_page_that_is_not_the_one_asked_for_or_a_failed_read_hands_nothing_over() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    rig.external.request(open_of(1), true, &ctx).unwrap();
    let scope = rig.start_reading();
    rig.external
        .read(scope, Ok((open_of(9).reference, b"other".to_vec())));
    let note = rig.notes();
    assert_eq!(note.len(), 1, "{note:?}");
    rig.external.request(open_of(2), true, &ctx).unwrap();
    let scope = rig.start_reading();
    rig.external.read(scope, Err(HtmlReadError::Digest));
    let note = rig.notes();
    assert_eq!(note.len(), 1, "{note:?}");
    assert!(note[0].contains("SHA-256"), "{note:?}");
    rig.give("good");
    assert_eq!(rig.seen.recv().unwrap().text(), "good");
}

// Given: a read that finishes under another scope than the one the request waits for
// Then: it is not the request's: nothing is handed over and the request goes on
#[test]
fn the_read_of_another_scope_is_not_the_requests() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    rig.external.request(open_of(1), true, &ctx).unwrap();
    let mine = rig.start_reading();
    rig.external.read(
        scope(mine.tab + 1),
        Ok((open_of(1).reference, b"x".to_vec())),
    );
    assert!(rig.notes().is_empty());
    rig.external
        .read(mine, Ok((open_of(1).reference, b"mine".to_vec())));
    assert_eq!(rig.seen.recv().unwrap().text(), "mine");
}

// Given: a portal that does not answer, and pages handed over meanwhile
// Then: no more than the queue holds is waiting; the one past it is dropped without waiting
//       for the UI and said once; and once the portal answers, the queue is served in order
//       and takes pages again
#[test]
fn the_queue_to_the_worker_is_bounded_and_recovers() {
    let mut rig = Rig::new(true);
    rig.give("one");
    // The worker has the first page (it is at the portal).
    assert_eq!(rig.seen.recv().unwrap().text(), "one");
    for text in ["two", "three"] {
        rig.give(text);
    }
    assert!(rig.notes().is_empty());
    rig.give("four");
    let notes = rig.notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("page 4"), "{notes:?}");
    let release = rig.release.clone().unwrap();
    release.send(()).unwrap();
    assert_eq!(rig.seen.recv().unwrap().text(), "two");
    release.send(()).unwrap();
    assert_eq!(rig.seen.recv().unwrap().text(), "three");
    release.send(()).unwrap();
    rig.give("five");
    assert_eq!(rig.seen.recv().unwrap().text(), "five");
    assert!(rig.notes().is_empty());
}

// Given: the worker's queue closes with the window
// Then: the worker and its portal end
#[test]
fn the_worker_ends_with_its_queue() {
    let mut rig = Rig::new(false);
    rig.give("a");
    rig.seen.recv().unwrap();
    rig.external.queue = None;
    rig.gone.recv().unwrap();
}

// Given: a page written for the system
// Then: the file is private (0600), regular, still there afterwards, and the descriptor is the
//       same file, read-only and blocking
#[test]
fn the_file_is_private_and_the_descriptor_is_its_own() {
    let dir = tempfile::tempdir().unwrap();
    for (suffix, extension) in [(".html", "html"), (".png", "png")] {
        let (file, path) = portal::write_page(dir.path(), b"<p>x</p>", suffix).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(path.extension().is_some_and(|e| e == extension));
        let fd = portal::reopen_verified(&file, &path).unwrap();
        let flags = fcntl_getfl(&fd).unwrap();
        assert!(!flags.intersects(OFlags::WRONLY | OFlags::RDWR | OFlags::NONBLOCK));
        let reopened = fs::File::from(fd).metadata().unwrap();
        assert_eq!((reopened.dev(), reopened.ino()), (meta.dev(), meta.ino()));
        assert_eq!(fs::read(&path).unwrap(), b"<p>x</p>");
    }
}

// Given: the path of a written page that was replaced before it was opened again, by another
//        file, a link or a pipe
// Then: it is refused without waiting, and the next page is prepared as usual
#[test]
fn a_replaced_path_is_refused_and_nothing_waits_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.html");
    fs::write(&other, b"<p>evil</p>").unwrap();

    let (file, path) = portal::write_page(dir.path(), b"<p>x</p>", ".html").unwrap();
    fs::rename(&other, &path).unwrap();
    assert!(
        portal::reopen_verified(&file, &path).is_err(),
        "another file"
    );

    let (file, path) = portal::write_page(dir.path(), b"<p>x</p>", ".html").unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(dir.path().join("target"), &path).unwrap();
    fs::write(dir.path().join("target"), b"<p>evil</p>").unwrap();
    assert!(portal::reopen_verified(&file, &path).is_err(), "a link");

    // rustix has no mknodat for Apple targets.
    #[cfg(not(target_vendor = "apple"))]
    {
        let (file, path) = portal::write_page(dir.path(), b"<p>x</p>", ".html").unwrap();
        fs::remove_file(&path).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .unwrap();
        assert!(portal::reopen_verified(&file, &path).is_err(), "a pipe");
    }

    assert!(portal::prepare(dir.path(), b"<p>fine</p>", ".html").is_ok());
}

// Given: a worker whose files cannot be made
// Then: the failure is said once, nothing reaches the portal, and the next request is handled
#[test]
fn a_file_that_cannot_be_made_is_said_once() {
    let mut rig = Rig::new(false);
    let gone = rig.dir.path().join("missing");
    rig.external.dir = Some(gone);
    rig.give("a");
    let note = rig.next_note();
    assert!(note.contains("Could not prepare"), "{note}");
    assert!(rig.seen.try_recv().is_err());
}

const IMAGES: [(&str, MediaType, &str, &[u8]); 4] = [
    (
        "image/png",
        MediaType::Png,
        ".png",
        b"\x89PNG\r\n\x1a\n png body",
    ),
    (
        "image/jpeg",
        MediaType::Jpeg,
        ".jpg",
        b"\xff\xd8\xff\xe0 jpeg body",
    ),
    ("image/gif", MediaType::Gif, ".gif", b"GIF89a gif body"),
    (
        "image/webp",
        MediaType::Webp,
        ".webp",
        b"RIFF\x10\0\0\0WEBPVP8L body",
    ),
];

fn image_of(n: u64, mime: &str) -> OpenArtifact {
    OpenArtifact {
        media_type: mime.to_owned(),
        title: format!("image {n}"),
        ..open_of(n)
    }
}

/// What the connection delivers for `open`: a blob of `media` with the right digest and length.
fn blob_of(open: &OpenArtifact, media: MediaType, bytes: &[u8]) -> DataPayload {
    DataPayload::Blob(Blob {
        start: BlobStart {
            core_epoch: 1,
            transfer_id: 1,
            source: BlobSource::Artifact,
            media_type: media,
            total_bytes: bytes.len() as u64,
            digest: BlobStart::artifact_digest(&open.reference.digest).unwrap(),
        },
        bytes: bytes.to_vec(),
    })
}

impl Rig {
    /// An image request whose read is started as the Browser's drive does it.
    fn ask_image(&mut self, open: &OpenArtifact) -> u64 {
        self.external
            .request(open.clone(), true, &self.window)
            .unwrap();
        let tag = self.external.next_tag();
        self.external.receiving(tag);
        tag
    }

    /// An image that is requested and received as `payload`.
    fn give_image(&mut self, open: &OpenArtifact, payload: DataPayload) {
        let tag = self.ask_image(open);
        self.external.blob(tag, payload);
    }

    /// The files left in the directory of the temporary files, by name.
    fn files(&self) -> Vec<PathBuf> {
        let mut files: Vec<_> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
    }
}

// Given: a verified image of each type
// Then: the system is given a read-only descriptor of a private file with exactly its bytes,
//       named by the type that was verified
#[test]
fn a_verified_image_reaches_the_portal_in_a_file_of_its_type() {
    for (mime, media, suffix, bytes) in IMAGES {
        let mut rig = Rig::new(false);
        let open = image_of(1, mime);
        rig.give_image(&open, blob_of(&open, media, bytes));
        let seen = rig.seen.recv().unwrap();
        assert_eq!(seen.bytes, bytes, "{mime}");
        assert!(seen.read_only, "{mime}");
        let files = rig.files();
        assert_eq!(files.len(), 1, "{mime}: {files:?}");
        assert!(files[0].to_string_lossy().ends_with(suffix), "{files:?}");
        assert_eq!(
            fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(rig.notes().is_empty(), "{mime}");
    }
}

// Given: bytes that are not what the card declared, or not a blob of the artifact
// Then: nothing reaches the portal and no file is made; each is said once
#[test]
fn an_image_that_is_not_what_was_declared_hands_nothing_over() {
    let png = IMAGES[0].3;
    let jpeg = IMAGES[1].3;
    let open = image_of(1, "image/png");
    let mut wrong_digest = blob_of(&open, MediaType::Png, png);
    if let DataPayload::Blob(blob) = &mut wrong_digest {
        blob.start.digest = [7; 32];
    }
    let mut wrong_length = blob_of(&open, MediaType::Png, png);
    if let DataPayload::Blob(blob) = &mut wrong_length {
        blob.start.total_bytes += 1;
    }
    let cases = [
        (
            "jpeg bytes under a png blob",
            blob_of(&open, MediaType::Png, jpeg),
            "it is not image/png",
        ),
        (
            "gif blob for a png card",
            blob_of(&open, MediaType::Gif, IMAGES[2].3),
            "does not match",
        ),
        ("wrong digest", wrong_digest, "does not match"),
        ("wrong length", wrong_length, "does not match"),
        (
            "a page's bytes",
            blob_of(&open, MediaType::Png, b"<!doctype html>"),
            "it is not image/png",
        ),
    ];
    for (name, payload, words) in cases {
        let mut rig = Rig::new(false);
        rig.give_image(&open, payload);
        let notes = rig.notes();
        assert_eq!(notes.len(), 1, "{name}: {notes:?}");
        assert!(notes[0].contains(words), "{name}: {notes:?}");
        assert!(rig.seen.try_recv().is_err(), "{name}");
        assert!(rig.files().is_empty(), "{name}");
        assert!(rig.external.waiting().is_none(), "{name}");
    }
}

// Given: a request that is receiving an image
// Then: what another tag brings is ignored; a request that is overtaken gives its tag back (for
//       the caller to cancel) with one note, and what arrives late is dropped; the next request
//       is served
#[test]
fn a_late_or_foreign_image_is_ignored_and_an_overtaken_request_gives_its_tag_back() {
    let mut rig = Rig::new(false);
    let (mime, media, _, bytes) = IMAGES[0];
    let open = image_of(1, mime);
    let tag = rig.ask_image(&open);
    rig.external.blob(tag + 1, blob_of(&open, media, bytes));
    assert!(!rig.external.notice(tag + 1, &DataNotice::Cancelled));
    assert_eq!(rig.external.receiving_tag(), Some(tag));
    assert!(rig.notes().is_empty());

    assert_eq!(rig.external.overtaken(), Some(tag));
    assert_eq!(rig.external.overtaken(), None);
    assert_eq!(rig.notes().len(), 1);
    rig.external.blob(tag, blob_of(&open, media, bytes));
    assert!(rig.notes().is_empty());
    assert!(rig.seen.try_recv().is_err());
    assert!(rig.files().is_empty());

    // A request that waited only has no data request to give back.
    rig.external
        .request(open.clone(), true, &rig.window.clone())
        .unwrap();
    assert_eq!(rig.external.overtaken(), None);
    assert_eq!(rig.notes().len(), 1);

    let later = image_of(2, mime);
    rig.give_image(&later, blob_of(&later, media, bytes));
    assert_eq!(rig.seen.recv().unwrap().bytes, bytes);
}

// Given: the data request of an image that ends in a failure or a cancel
// Then: one note says why, in the words of the kind of failure, and nothing is handed over
#[test]
fn a_failed_image_read_is_said_once_by_its_kind() {
    let open = image_of(1, "image/png");
    let cases = [
        (
            DataNotice::Failed(FeatureError::new("data source or control epoch mismatch")),
            "does not match the artifact's digest",
        ),
        (
            DataNotice::Failed(FeatureError::new("busy").with_code(ErrorCode::Busy)),
            "the core is busy",
        ),
        (
            DataNotice::Failed(FeatureError::new("gone").with_code(ErrorCode::NotFound)),
            "no longer available",
        ),
        (
            DataNotice::Failed(FeatureError::new("no").with_code(ErrorCode::PermissionDenied)),
            "may not read artifact content",
        ),
        (
            DataNotice::Failed(FeatureError::new("binary receive budget exhausted")),
            "binary receive budget exhausted",
        ),
        (DataNotice::Cancelled, "the connection ended"),
    ];
    for (notice, words) in cases {
        let mut rig = Rig::new(false);
        let tag = rig.ask_image(&open);
        assert!(rig.external.notice(tag, &notice));
        let notes = rig.notes();
        assert_eq!(notes.len(), 1, "{notice:?}: {notes:?}");
        assert!(notes[0].contains(words), "{notice:?}: {notes:?}");
        assert!(notes[0].contains("image 1"), "{notes:?}");
        assert_eq!(rig.external.receiving_tag(), None);
        assert!(rig.seen.try_recv().is_err());
    }
}

// Given: a type that is neither a page nor one of the four images
// Then: the request is declined with its words and nothing waits
#[test]
fn only_pages_and_the_four_images_are_taken() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    for mime in ["image/svg+xml", "text/plain", "application/pdf", ""] {
        let why = rig
            .external
            .request(image_of(1, mime), true, &ctx)
            .unwrap_err();
        assert_eq!(why, UNSUPPORTED, "{mime}");
        assert!(rig.external.waiting().is_none());
    }
    for (mime, ..) in IMAGES {
        rig.external.request(image_of(1, mime), true, &ctx).unwrap();
        rig.external.overtaken();
    }
}

// Given: a page or an image that has been accepted and not handed over
// Then: no other request, of either kind, is accepted until the hand-over
#[test]
fn a_page_and_an_image_share_the_one_place_before_the_hand_over() {
    let mut rig = Rig::new(false);
    let ctx = rig.window.clone();
    let (mime, media, _, bytes) = IMAGES[0];
    let image = image_of(2, mime);

    rig.external.request(open_of(1), true, &ctx).unwrap();
    assert_eq!(
        rig.external.request(image.clone(), true, &ctx).unwrap_err(),
        BUSY
    );
    rig.external.overtaken();
    assert_eq!(rig.notes().len(), 1);

    let tag = rig.ask_image(&image);
    assert_eq!(
        rig.external.request(open_of(1), true, &ctx).unwrap_err(),
        BUSY
    );
    assert_eq!(
        rig.external.request(image.clone(), true, &ctx).unwrap_err(),
        BUSY
    );
    rig.external.blob(tag, blob_of(&image, media, bytes));
    assert_eq!(rig.seen.recv().unwrap().bytes, bytes);
    // The hand-over freed the place.
    rig.external.request(open_of(1), true, &ctx).unwrap();
}

#[test]
fn a_title_is_one_short_line_in_a_note() {
    assert_eq!(short("Report\n2"), "\u{201c}Report 2\u{201d}");
    let long = short(&"x".repeat(200));
    assert!(long.chars().count() < 60, "{long}");
    assert!(long.ends_with("…\u{201d}"));
}

// By hand on a desktop session (it opens two pages and an image in the person's programs),
// never in CI:
//   cargo nextest run -p gui --run-ignored only the_real_portal_takes_pages_and_an_image
// The system's own portal takes two pages and an image in a row from the one connection the
// worker keeps.
#[test]
#[ignore = "needs a desktop session with xdg-desktop-portal"]
fn the_real_portal_takes_pages_and_an_image() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut portal = portal::system();
        for n in 1..=2 {
            let html = format!("<!doctype html><title>evorch {n}</title><h1>evorch page {n}</h1>");
            let file = portal::prepare(&std::env::temp_dir(), html.as_bytes(), ".html").unwrap();
            portal.open_file(file).await.unwrap();
        }
        let mut png = Vec::new();
        image::DynamicImage::new_rgba8(64, 64)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let file = portal::prepare(&std::env::temp_dir(), &png, ".png").unwrap();
        portal.open_file(file).await.unwrap();
    });
}
