//! The output of shell jobs as a conversation's cards show it.
//!
//! A card that is drawn asks (once per projection) for the retained output of the job it
//! belongs to; the shell job output events of the same projection then extend what was read.
//! The output is a copy the core already keeps: nothing here is sent to a model, stored, or
//! shared with the execution panel's selection. The state lives in the disposable [`Cache`]
//! (`super::cache::Cache`), so a new projection drops it, and a job the catalog no longer
//! holds takes its output with it.
use std::collections::BTreeMap;

use workbench_protocol::{
    ids::{RunId, ThreadId},
    namespaces::execution::shell::{
        MAX_SHELL_TAIL_BYTES, ReadShellOutput, ShellJobView, ShellOutput,
    },
};

use super::shell_jobs::{JobCatalog, Tail};

/// A job as the core names it: the thread and run it ran in, and its unique id.
pub type TailKey = (ThreadId, RunId, String);

pub fn key_of(job: &ShellJobView) -> TailKey {
    (job.thread.clone(), job.run.clone(), job.job_uid.clone())
}

/// The read that fills the output of `key`.
pub fn read_request(key: &TailKey) -> ReadShellOutput {
    ReadShellOutput {
        thread: key.0.clone(),
        run: key.1.clone(),
        job_uid: key.2.clone(),
        offset: 0,
        max_bytes: MAX_SHELL_TAIL_BYTES as u32,
    }
}

pub fn key_of_output(output: &ShellOutput) -> TailKey {
    (
        output.thread.clone(),
        output.run.clone(),
        output.job_uid.clone(),
    )
}

pub fn key_of_request(request: &ReadShellOutput) -> TailKey {
    (
        request.thread.clone(),
        request.run.clone(),
        request.job_uid.clone(),
    )
}

/// The only job of `run` whose start call is `call_id`; none when no job or several claim it.
pub fn job_of_call<'a>(
    catalog: &'a JobCatalog,
    thread: &ThreadId,
    run: &RunId,
    call_id: &str,
) -> Option<&'a ShellJobView> {
    unique(catalog, thread, run, |job| {
        job.source_call_id.as_deref() == Some(call_id)
    })
}

/// The only job of `run` that carries `handle`; none when no job or several do.
pub fn job_of_handle<'a>(
    catalog: &'a JobCatalog,
    thread: &ThreadId,
    run: &RunId,
    handle: &str,
) -> Option<&'a ShellJobView> {
    unique(catalog, thread, run, |job| job.handle == handle)
}

fn unique<'a>(
    catalog: &'a JobCatalog,
    thread: &ThreadId,
    run: &RunId,
    matches: impl Fn(&ShellJobView) -> bool,
) -> Option<&'a ShellJobView> {
    let mut found = None;
    for (_, job) in catalog
        .jobs
        .range((run.clone(), String::new())..)
        .take_while(|(key, _)| &key.0 == run)
    {
        if &job.thread == thread && matches(job) {
            if found.is_some() {
                return None;
            }
            found = Some(job);
        }
    }
    found
}

/// Whether the read of `key` that `projection` queued is still the one this projection waits
/// for. A read queued before a resync, or one whose job left the catalog, is not sent.
pub fn pending(shared: &super::Shared, projection: u64, key: &TailKey) -> bool {
    shared.projection == projection && shared.cache.shell_tails.asked(key)
}

/// The read of `key` that `projection` queued will not be sent (no session, or no room).
/// What the next projection asks for is its own.
pub fn refuse(shared: &mut super::Shared, projection: u64, key: &TailKey, reason: &str) {
    if shared.projection == projection {
        shared.cache.shell_tails.failed(key, reason.to_owned());
    }
}

/// The answer to the read `projection` sent for `key`. Another projection's answer is not
/// this one's: its cache was replaced, and a card asks again.
pub fn answer(
    shared: &mut super::Shared,
    projection: u64,
    key: &TailKey,
    result: Result<ShellOutput, String>,
) {
    if shared.projection != projection {
        return;
    }
    match result {
        Ok(output) => shared.cache.shell_tails.read(output),
        Err(reason) => shared.cache.shell_tails.failed(key, reason),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadState {
    /// The read was sent and has no answer yet.
    Asked,
    Done,
    /// The read did not give the output; it is not asked again in this projection.
    Failed(String),
}

#[derive(Clone)]
struct Entry {
    tail: Tail,
    read: ReadState,
}

/// What a card shows of a job's output.
pub struct TailView<'a> {
    pub text: &'a str,
    /// Earlier output is missing: it was never seen here, or is past the retained size.
    pub gap: bool,
    pub read: &'a ReadState,
}

#[derive(Default, Clone)]
pub struct ShellTails {
    entries: BTreeMap<TailKey, Entry>,
}

impl ShellTails {
    pub fn view(&self, key: &TailKey) -> Option<TailView<'_>> {
        self.entries.get(key).map(|entry| TailView {
            text: &entry.tail.text,
            gap: entry.tail.gap,
            read: &entry.read,
        })
    }

    /// The read of `key` was sent and has no answer yet.
    pub fn asked(&self, key: &TailKey) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| entry.read == ReadState::Asked)
    }

    pub fn contains(&self, key: &TailKey) -> bool {
        self.entries.contains_key(key)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The read of `key` is about to be sent. False when the projection already asked (or
    /// the job is not in the catalog), so one job is read once however many cards show it.
    pub fn begin(&mut self, catalog: &JobCatalog, key: &TailKey) -> bool {
        if self.entries.contains_key(key)
            || !catalog.jobs.contains_key(&(key.1.clone(), key.2.clone()))
        {
            return false;
        }
        self.entries.insert(
            key.clone(),
            Entry {
                tail: Tail::default(),
                read: ReadState::Asked,
            },
        );
        true
    }

    /// The read of `key` ended without output. Nothing is asked again.
    pub fn failed(&mut self, key: &TailKey, reason: String) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.read = ReadState::Failed(reason);
        }
    }

    /// The core's answer to a read: merged with whatever the stream gave meanwhile.
    pub fn read(&mut self, output: ShellOutput) {
        let key = key_of_output(&output);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.tail.read(output);
            entry.read = ReadState::Done;
        }
    }

    /// A chunk of the stream; only a job whose output was asked for keeps it.
    pub fn append(&mut self, key: &TailKey, offset: u64, chunk: &str) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.tail.append(offset, chunk);
        }
    }

    /// Drops the output of every job the catalog no longer holds.
    pub fn retain(&mut self, catalog: &JobCatalog) {
        self.entries
            .retain(|key, _| catalog.jobs.contains_key(&(key.1.clone(), key.2.clone())));
    }
}

#[cfg(test)]
#[path = "transcript_shell_output_tests.rs"]
mod tests;
