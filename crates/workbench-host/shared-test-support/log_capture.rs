//! Captures the `tracing` events of a test process as structured lines, so a
//! test can check which reason the projection logged for the path it drove.
//!
//! The subscriber is process-wide and installed once. Every projection draws
//! its own epoch, so a test selects its lines by epoch and never sees another
//! test's.
#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    sync::{Mutex, Once},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    Layer,
    layer::{Context, SubscriberExt},
    util::SubscriberInitExt,
};

/// One captured event: its target, message and fields as text.
#[derive(Debug, Clone)]
pub struct Line {
    pub target: String,
    pub level: tracing::Level,
    pub message: String,
    pub fields: BTreeMap<String, String>,
}

impl Line {
    pub fn text(&self, field: &str) -> &str {
        self.fields
            .get(field)
            .unwrap_or_else(|| panic!("no field {field} in {self:?}"))
    }
    pub fn number(&self, field: &str) -> u64 {
        self.text(field)
            .parse()
            .unwrap_or_else(|_| panic!("field {field} is not a number in {self:?}"))
    }
    /// Every value, name and the message: what a reader of the log would see.
    pub fn rendered(&self) -> String {
        format!("{} {:?}", self.message, self.fields)
    }
}

static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

#[derive(Default)]
struct Fields(BTreeMap<String, String>, String);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.to_owned());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record(field, format!("{value:?}"));
    }
}
impl Fields {
    fn record(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.1 = value;
        } else {
            self.0.insert(field.name().to_owned(), value);
        }
    }
}

struct Capture;

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        LINES.lock().unwrap().push(Line {
            target: event.metadata().target().to_owned(),
            level: *event.metadata().level(),
            message: fields.1,
            fields: fields.0,
        });
    }
}

/// Starts capturing. Call before the code under test logs.
pub fn install() {
    INSTALL.call_once(|| {
        tracing_subscriber::registry()
            .with(Capture)
            .try_init()
            .expect("no other global subscriber in a workbench-host test");
    });
}

/// The epoch changes of the projection that was at `previous_epoch`.
pub fn epoch_changes(previous_epoch: u64) -> Vec<Line> {
    lines_where("epoch_changed", "previous_epoch", previous_epoch)
}

/// The scope revocations of the projection at `epoch`.
pub fn scope_revocations(epoch: u64) -> Vec<Line> {
    lines_where("scope_revoked", "epoch", epoch)
}

fn lines_where(event: &str, field: &str, value: u64) -> Vec<Line> {
    LINES
        .lock()
        .unwrap()
        .iter()
        .filter(|line| {
            line.target.starts_with("workbench_host::projection")
                && line.fields.get("event").map(String::as_str) == Some(event)
                && line.fields.get(field).map(String::as_str) == Some(&value.to_string())
        })
        .cloned()
        .collect()
}

/// Every field of an epoch change, and nothing else: ids, titles and error
/// text have no field to land in. Sorted, as the captured map is.
pub const EPOCH_CHANGE_FIELDS: [&str; 15] = [
    "approvals_gone",
    "dropped",
    "epoch",
    "error_code",
    "event",
    "previous_epoch",
    "reason",
    "receipts_gone",
    "replay_events",
    "runs_gone",
    "snapshots",
    "subscribers",
    "questions_gone",
    "threads_gone",
    "threads_moved",
];

/// The one epoch change logged for `previous_epoch`, with the fixed field set.
pub fn the_epoch_change(previous_epoch: u64) -> Line {
    let mut lines = epoch_changes(previous_epoch);
    assert_eq!(lines.len(), 1, "one line per epoch change: {lines:?}");
    let line = lines.remove(0);
    let mut expected = EPOCH_CHANGE_FIELDS.to_vec();
    expected.sort_unstable();
    assert_eq!(
        line.fields.keys().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(line.level, tracing::Level::INFO);
    line
}
