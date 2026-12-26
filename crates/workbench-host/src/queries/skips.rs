//! What one model refresh left out because stored rows did not decode.
//!
//! A refresh shows everything it can read. A row whose stored value does not decode hides
//! only what depends on it, and is counted here by kind, so the refresh can tell the user
//! once, not on every pass that meets the same row again. Only a failed decode counts;
//! see [`lookup`].

use std::collections::BTreeMap;

use event_bus::{DiagnosticEvent, DiagnosticSeverity};
use workbench_protocol::ids::ThreadId;

/// What kind of stored row did not decode. The label is fixed text, never stored data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SkipKind {
    Thread,
    PlanProgress,
    PlanLink,
    Reminder,
    Lane,
    ThreadRuns,
    RunContext,
    Question,
    Receipt,
    Submission,
    Preview,
    RunThread,
}

impl SkipKind {
    fn label(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::PlanProgress => "plan_progress",
            Self::PlanLink => "plan_link",
            Self::Reminder => "reminder",
            Self::Lane => "lane",
            Self::ThreadRuns => "thread_runs",
            Self::RunContext => "run_context",
            Self::Question => "question",
            Self::Receipt => "receipt",
            Self::Submission => "submission",
            Self::Preview => "preview",
            Self::RunThread => "run_thread",
        }
    }
}

/// The thread the skipped rows of a kind belong to, when they all belong to one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Thread(String),
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Tally {
    count: u32,
    scope: Scope,
}

/// The rows one refresh skipped, by kind. The memory it takes follows the number of kinds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ReadSkips {
    kinds: BTreeMap<SkipKind, Tally>,
    /// Unanswered questions stored before question groups, by conversation. Nobody can answer
    /// them any more: the agent has to ask again. Told once per conversation, on its own.
    legacy_pending: BTreeMap<String, u32>,
}

impl ReadSkips {
    /// Counts `count` skipped rows of `kind`. `thread` names the thread they belong to when
    /// it is known; a thread that is not a valid identifier is as good as unknown.
    pub(crate) fn add(&mut self, kind: SkipKind, thread: Option<&str>, count: u32) {
        if count == 0 {
            return;
        }
        let thread = thread.filter(|id| ThreadId::new(*id).is_ok());
        let tally = self.kinds.entry(kind).or_insert_with(|| Tally {
            count: 0,
            scope: match thread {
                Some(id) => Scope::Thread(id.to_owned()),
                None => Scope::Mixed,
            },
        });
        tally.count = tally.count.saturating_add(count);
        if !matches!((&tally.scope, thread), (Scope::Thread(own), Some(id)) if own == id) {
            tally.scope = Scope::Mixed;
        }
    }

    /// Counts `count` unanswered questions of the old format that belong to `thread`.
    pub(crate) fn add_legacy_pending(&mut self, thread: Option<&str>, count: u32) {
        if count == 0 {
            return;
        }
        let key = thread
            .filter(|id| ThreadId::new(*id).is_ok())
            .unwrap_or_default()
            .to_owned();
        let total = self.legacy_pending.entry(key).or_default();
        *total = total.saturating_add(count);
    }

    /// The diagnostics this refresh owes: one for each kind that `previous`, the last
    /// refresh that read the whole database, did not have, or that has grown or moved to
    /// another thread since. A kind that only shrank was announced already.
    pub(crate) fn announcements_after(&self, previous: &Self) -> Vec<DiagnosticEvent> {
        let legacy = self
            .legacy_pending
            .iter()
            .filter(|(thread, now)| {
                previous
                    .legacy_pending
                    .get(*thread)
                    .is_none_or(|before| *now > before)
            })
            .map(|(thread, now)| DiagnosticEvent {
                source: "workbench_projection".into(),
                severity: DiagnosticSeverity::Warning,
                code: event_bus::event::diagnostic_codes::WORKBENCH_MODEL_ROW_SKIPPED.into(),
                detail: format!("kind=legacy_question_pending count={now}"),
                run_id: None,
                thread_id: (!thread.is_empty()).then(|| thread.clone()),
                call_id: None,
            });
        self.kinds
            .iter()
            .filter(|(kind, now)| match previous.kinds.get(kind) {
                None => true,
                Some(before) => now.count > before.count || now.scope != before.scope,
            })
            .map(|(kind, now)| DiagnosticEvent {
                source: "workbench_projection".into(),
                severity: DiagnosticSeverity::Warning,
                code: event_bus::event::diagnostic_codes::WORKBENCH_MODEL_ROW_SKIPPED.into(),
                detail: format!("kind={} count={}", kind.label(), now.count),
                run_id: None,
                thread_id: match &now.scope {
                    Scope::Thread(id) => Some(id.clone()),
                    Scope::Mixed => None,
                },
                call_id: None,
            })
            .chain(legacy)
            .collect()
    }
}

/// What a lookup of one row found.
pub(crate) enum Lookup<T> {
    Found(T),
    Absent,
    /// The row exists and its stored value did not decode; counted in the skips.
    Unreadable,
}

/// Sorts the result of a single-row read into [`Lookup`]. A failure of the decode is an
/// unreadable row; every other failure (the statement, the connection, the database)
/// stays an error, so a broken database is never reported as a damaged row.
pub(crate) fn lookup<T>(
    result: Result<Option<T>, storage::StorageError>,
    skips: &mut ReadSkips,
    kind: SkipKind,
    thread: Option<&str>,
) -> Result<Lookup<T>, storage::StorageError> {
    match result {
        Ok(Some(value)) => Ok(Lookup::Found(value)),
        Ok(None) => Ok(Lookup::Absent),
        Err(error) if error.is_data_decode_error() => {
            skips.add(kind, thread, 1);
            Ok(Lookup::Unreadable)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skips(entries: &[(SkipKind, Option<&str>, u32)]) -> ReadSkips {
        let mut skips = ReadSkips::default();
        for (kind, thread, count) in entries {
            skips.add(*kind, *thread, *count);
        }
        skips
    }

    fn told(now: &ReadSkips, before: &ReadSkips) -> Vec<(String, Option<String>)> {
        now.announcements_after(before)
            .into_iter()
            .map(|event| (event.detail, event.thread_id))
            .collect()
    }

    #[test]
    fn a_kind_is_told_when_it_appears_grows_or_moves_and_not_when_it_repeats_or_shrinks() {
        let one = skips(&[(SkipKind::Question, Some("thread-a"), 1)]);
        let nothing = ReadSkips::default();
        assert_eq!(
            told(&one, &nothing),
            [("kind=question count=1".into(), Some("thread-a".into()))]
        );
        assert!(told(&one, &one).is_empty());

        let three = skips(&[(SkipKind::Question, Some("thread-a"), 3)]);
        assert_eq!(told(&three, &one).len(), 1);
        assert!(told(&one, &three).is_empty());

        let elsewhere = skips(&[(SkipKind::Question, Some("thread-b"), 1)]);
        assert_eq!(told(&elsewhere, &one).len(), 1);

        assert!(told(&nothing, &one).is_empty());
        assert_eq!(told(&one, &nothing).len(), 1);
    }

    #[test]
    fn rows_of_several_threads_or_of_none_name_no_thread() {
        let several = skips(&[
            (SkipKind::Receipt, Some("thread-a"), 1),
            (SkipKind::Receipt, Some("thread-b"), 2),
        ]);
        assert_eq!(
            told(&several, &ReadSkips::default()),
            [("kind=receipt count=3".into(), None)]
        );
        let unplaced = skips(&[
            (SkipKind::Thread, None, 2),
            (SkipKind::Preview, Some(""), 1),
        ]);
        assert_eq!(
            told(&unplaced, &ReadSkips::default()),
            [
                ("kind=thread count=2".into(), None),
                ("kind=preview count=1".into(), None)
            ]
        );
    }

    #[test]
    fn a_zero_count_is_not_a_skip() {
        assert!(
            skips(&[(SkipKind::Lane, Some("thread-a"), 0)])
                .kinds
                .is_empty()
        );
    }

    #[test]
    fn only_a_failed_decode_is_an_unreadable_row() {
        use storage::StorageError;
        let mut skips = ReadSkips::default();
        let found = lookup(Ok(Some(1)), &mut skips, SkipKind::Lane, None).unwrap();
        assert!(matches!(found, Lookup::Found(1)));
        let absent = lookup::<u8>(Ok(None), &mut skips, SkipKind::Lane, None).unwrap();
        assert!(matches!(absent, Lookup::Absent));
        assert!(skips.kinds.is_empty());

        let decode = StorageError::Serialization("not json".into());
        let unreadable = lookup::<u8>(Err(decode), &mut skips, SkipKind::Lane, None).unwrap();
        assert!(matches!(unreadable, Lookup::Unreadable));
        assert_eq!(skips.kinds[&SkipKind::Lane].count, 1);

        for failure in [
            StorageError::Sqlite(rusqlite::Error::QueryReturnedNoRows),
            StorageError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )),
        ] {
            assert!(lookup::<u8>(Err(failure), &mut skips, SkipKind::Lane, None).is_err());
        }
        assert_eq!(skips.kinds[&SkipKind::Lane].count, 1);
    }
}
