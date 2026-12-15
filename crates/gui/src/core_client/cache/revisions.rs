//! In-memory versions of the contents of each history projection. A run page
//! and a thread page can hand back different revisions of the same (run, index).

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
};

use workbench_protocol::views::CommittedMessage;

pub(in crate::core_client) type Revision = u64;

pub(in crate::core_client) fn next() -> Revision {
    // The same egui view can outlive a replacement or clone of a Cache.
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

#[derive(Clone, Default)]
pub(super) struct Revisions {
    pub threads: HashMap<String, Rows>,
    pub runs: HashMap<String, Rows>,
    bodies: HashMap<String, Revision>,
}

impl Revisions {
    pub fn body_read(&mut self, id: &str) {
        self.bodies.insert(id.to_owned(), next());
    }

    pub fn body(&self, id: &str) -> Option<Revision> {
        self.bodies.get(id).copied()
    }
}

#[derive(Clone, Default)]
pub(in crate::core_client) struct Rows(HashMap<String, HashMap<u64, Revision>>);

impl Rows {
    pub(super) fn update(&mut self, row: &CommittedMessage) {
        let run = row.run.as_str();
        let revisions = if let Some(revisions) = self.0.get_mut(run) {
            revisions
        } else {
            self.0.entry(run.to_owned()).or_default()
        };
        revisions.insert(row.index.get(), next());
    }

    pub(super) fn replace(&mut self, rows: &[CommittedMessage]) {
        self.0.clear();
        for row in rows {
            self.update(row);
        }
    }

    pub(in crate::core_client) fn get(&self, row: &CommittedMessage) -> Option<Revision> {
        self.0.get(row.run.as_str())?.get(&row.index.get()).copied()
    }
}
