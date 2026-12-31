//! Which threads are reserved for a GitHub intake. A reserved thread takes no input unless an
//! intake is current for it.
//!
//! Invariant I-1: nothing external can reach a thread before its first GitHub start record is
//! committed. So a thread whose reservation is forgotten (its configuration gone, then a
//! restart, and no stored binding naming it) holds nothing from outside, and may become an
//! ordinary conversation. A later change that delivers external content to a thread must do it
//! only through a GitHub intake run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use config::{GithubRead, GithubSettings};
use runtime::AgentRuntime;
use storage::thread_root_start::StartKind;

pub(crate) const REFUSAL: &str =
    "This conversation is reserved for a GitHub intake that is not active.";

/// The intake threads this process has seen named, per configuration directory. It only grows,
/// so that a file that cannot be observed, or an older one, releases nothing. The lock is never
/// held across I/O.
static KNOWN: Mutex<BTreeMap<PathBuf, BTreeSet<String>>> = Mutex::new(BTreeMap::new());

fn known() -> MutexGuard<'static, BTreeMap<PathBuf, BTreeSet<String>>> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_known(dir: &Path, thread: &str) -> bool {
    known()
        .get(dir)
        .is_some_and(|threads| threads.contains(thread))
}

/// Adds the threads an observed file names to those seen.
pub(super) fn remember(dir: &Path, read: &GithubRead) {
    if let GithubRead::Observed(settings) = read {
        let threads = GithubSettings::designated_threads(settings).map(str::to_owned);
        known().entry(dir.to_owned()).or_default().extend(threads);
    }
}

/// Learns the threads the file in `dir` names as the core starts.
pub(crate) fn seed(dir: &Path) {
    remember(dir, &config::read_github(dir));
}

/// Learns the threads a settings save just wrote, before any read of the file.
pub(crate) fn saved(dir: &Path, text: &str) {
    remember(dir, &config::parse_github_text(text));
}

/// Forgets what this process saw in `dir`, as a restart would.
#[cfg(test)]
pub(crate) fn forget_for_test(dir: &Path) {
    known().remove(dir);
}

/// Whether `thread` is reserved. An observed file that names every intake thread decides what
/// the configuration reserves; otherwise the threads seen before and those of stored bindings
/// are reserved too. A thread that started as a GitHub intake stays reserved, and so does one
/// whose records cannot be read.
pub(crate) fn is_designated(dir: &Path, runtime: &AgentRuntime, thread: &str) -> bool {
    let read = config::read_github(dir);
    remember(dir, &read);
    let (named, incomplete) = match &read {
        GithubRead::Observed(settings) => (
            settings.designated_threads().any(|named| named == thread),
            !settings.designation_complete,
        ),
        GithubRead::Unobservable(_) => (false, true),
    };
    named || (incomplete && is_known(dir, thread)) || stored(runtime, thread, incomplete)
}

/// What storage keeps of the reservation: the start record of an intake and, where the file
/// does not decide alone, a stored binding.
fn stored(runtime: &AgentRuntime, thread: &str, incomplete: bool) -> bool {
    runtime
        .with_storage_reader(|db| {
            let started = db
                .thread_root_starts(thread)?
                .into_iter()
                .any(|start| start.kind() == StartKind::GithubIntake);
            Ok(started || (incomplete && db.github_thread_bound(thread)?))
        })
        .map_or(true, |found| found.unwrap_or(false))
}

/// Why input to `thread` is refused, if it is. Every ingress asks before its first write. A
/// current Discord intake keeps its own path, and so does a current GitHub one when
/// `exempt_github_current`: a path that would start an ordinary root passes `false`. `dir` is
/// the core's configuration directory; a host without one reserves nothing.
pub(crate) fn refusal(
    dir: Option<&Path>,
    runtime: &AgentRuntime,
    thread: &str,
    exempt_github_current: bool,
) -> Option<&'static str> {
    let dir = dir?;
    (is_designated(dir, runtime, thread)
        && crate::discord::host::intake_config(dir, thread).is_none()
        && !(exempt_github_current && super::host::intake_config(dir, thread).is_some()))
    .then_some(REFUSAL)
}
