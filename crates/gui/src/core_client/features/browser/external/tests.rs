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
use workbench_protocol::ids::{ProjectId, ThreadId};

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
    text: String,
    read_only: bool,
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
            let mut text = String::new();
            fs::File::from(file).read_to_string(&mut text).unwrap();
            let refuse = text.contains("refuse");
            self.seen.send(Seen { text, read_only }).unwrap();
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
            text: "<p>one</p>".to_owned(),
            read_only: true
        }
    );
    rig.give("<p>two</p>");
    assert_eq!(rig.seen.recv().unwrap().text, "<p>two</p>");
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
    assert_eq!(rig.seen.recv().unwrap().text, "fine");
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
    assert_eq!(rig.seen.recv().unwrap().text, "<p>1</p>");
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
    assert_eq!(rig.seen.recv().unwrap().text, "next");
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
    assert_eq!(rig.seen.recv().unwrap().text, "good");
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
    assert_eq!(rig.seen.recv().unwrap().text, "mine");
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
    assert_eq!(rig.seen.recv().unwrap().text, "one");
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
    assert_eq!(rig.seen.recv().unwrap().text, "two");
    release.send(()).unwrap();
    assert_eq!(rig.seen.recv().unwrap().text, "three");
    release.send(()).unwrap();
    rig.give("five");
    assert_eq!(rig.seen.recv().unwrap().text, "five");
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
    let (file, path) = portal::write_page(dir.path(), b"<p>x</p>").unwrap();
    let meta = fs::metadata(&path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert!(path.extension().is_some_and(|e| e == "html"));
    let fd = portal::reopen_verified(&file, &path).unwrap();
    let flags = fcntl_getfl(&fd).unwrap();
    assert!(!flags.intersects(OFlags::WRONLY | OFlags::RDWR | OFlags::NONBLOCK));
    let reopened = fs::File::from(fd).metadata().unwrap();
    assert_eq!((reopened.dev(), reopened.ino()), (meta.dev(), meta.ino()));
    assert_eq!(fs::read(&path).unwrap(), b"<p>x</p>");
}

// Given: the path of a written page that was replaced before it was opened again, by another
//        file, a link or a pipe
// Then: it is refused without waiting, and the next page is prepared as usual
#[test]
fn a_replaced_path_is_refused_and_nothing_waits_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.html");
    fs::write(&other, b"<p>evil</p>").unwrap();

    let (file, path) = portal::write_page(dir.path(), b"<p>x</p>").unwrap();
    fs::rename(&other, &path).unwrap();
    assert!(
        portal::reopen_verified(&file, &path).is_err(),
        "another file"
    );

    let (file, path) = portal::write_page(dir.path(), b"<p>x</p>").unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(dir.path().join("target"), &path).unwrap();
    fs::write(dir.path().join("target"), b"<p>evil</p>").unwrap();
    assert!(portal::reopen_verified(&file, &path).is_err(), "a link");

    // rustix has no mknodat for Apple targets.
    #[cfg(not(target_vendor = "apple"))]
    {
        let (file, path) = portal::write_page(dir.path(), b"<p>x</p>").unwrap();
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

    assert!(portal::prepare(dir.path(), b"<p>fine</p>").is_ok());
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

#[test]
fn a_title_is_one_short_line_in_a_note() {
    assert_eq!(short("Report\n2"), "\u{201c}Report 2\u{201d}");
    let long = short(&"x".repeat(200));
    assert!(long.chars().count() < 60, "{long}");
    assert!(long.ends_with("…\u{201d}"));
}

// By hand on a desktop session (it opens two pages in the person's browser), never in CI:
//   cargo nextest run -p gui --run-ignored only the_real_portal_takes_two_pages_from_one_connection
// The system's own portal takes two pages in a row from the one connection the worker keeps.
#[test]
#[ignore = "needs a desktop session with xdg-desktop-portal"]
fn the_real_portal_takes_two_pages_from_one_connection() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut portal = portal::system();
        for n in 1..=2 {
            let html = format!("<!doctype html><title>evorch {n}</title><h1>evorch page {n}</h1>");
            let file = portal::prepare(&std::env::temp_dir(), html.as_bytes()).unwrap();
            portal.open_file(file).await.unwrap();
        }
    });
}
