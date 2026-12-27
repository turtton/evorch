//! L1: what an enumeration logs and reports says nothing about what the project's files hold.
//!
//! A test binary of its own, as it collects every `log` record and `tracing` event of the
//! process. A dependency logs the patterns it compiles to a regular expression at DEBUG, which
//! the saved log of the product does not keep (the allowlist is tested in `evorch-core`).
#![cfg(unix)]

use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use cloud::sync::{EnumerateError, ExcludeReason, Limits, enumerate};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata};

/// The class of the pattern below, which therefore appears wherever the pattern is printed.
const MARKER: &str = "pS3NT1NELq";

/// A pattern that `globset` has to compile to a regular expression: it ends in a class.
const PATTERN: &str = "**/build-[0-9]*/[pS3NT1NELq]*.tm[p]\n";

/// Target and text of every record and event.
static LINES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn keep(target: &str, text: String) {
    LINES.lock().unwrap().push((target.to_owned(), text));
}

struct Records;

impl log::Log for Records {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        keep(record.target(), record.args().to_string());
    }

    fn flush(&self) {}
}

struct Events;

struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        write!(self.0, "{field}={value:?} ").unwrap();
    }
}

impl tracing::Subscriber for Events {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        let mut text = Text(attributes.metadata().name().to_owned() + " ");
        attributes.record(&mut text);
        keep(attributes.metadata().target(), text.0);
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut text = Text(String::new());
        event.record(&mut text);
        keep(event.metadata().target(), text.0);
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

#[test]
fn an_enumeration_logs_and_reports_no_content_of_the_project() {
    // Given: everything either logging facade emits is collected.
    log::set_logger(&Records).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    tracing::subscriber::set_global_default(Events).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let write = |path: &str, content: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    let run = || enumerate(&root, &Limits::PROVISIONAL, &AtomicBool::new(false));
    write(".gitignore", PATTERN);
    write(".git/info/exclude", PATTERN);
    write("x/build-7/pa.tmp", "temporary");
    // When
    let found = run().unwrap();
    // Then
    assert_eq!(found.excluded.counts.get(&ExcludeReason::Ignored), Some(&1));
    // The collection sees the line that would leak, so the check for `cloud` means something.
    assert!(
        LINES
            .lock()
            .unwrap()
            .iter()
            .any(|(target, text)| target.starts_with("globset") && text.contains(MARKER)),
        "the marker was not seen in a `globset` record"
    );
    let cloud_is_silent = || {
        assert!(
            !LINES
                .lock()
                .unwrap()
                .iter()
                .any(|(target, _)| target.starts_with("cloud")),
            "`cloud` logged during an enumeration"
        );
    };
    cloud_is_silent();

    // And no refusal repeats what the refused file holds.
    let refused = |error: EnumerateError| {
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(MARKER), "{shown}");
    };
    write(".gitignore", &format!("{MARKER}{{\n"));
    refused(run().unwrap_err());
    write(".gitignore", "");
    write(".git/info/exclude", &format!("{MARKER}{{\n"));
    refused(run().unwrap_err());
    write(".git/info/exclude", "");
    for gitfile in [MARKER.to_owned(), format!("gitdir: {MARKER}\n")] {
        write("nested/.git", &gitfile);
        refused(run().unwrap_err());
    }
    cloud_is_silent();
}
