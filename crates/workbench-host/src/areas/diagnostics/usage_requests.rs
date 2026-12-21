//! The request log: one page of the retained requests, newest first (`list_usage_requests`).
//!
//! A page is read in SQL, under the conditions of the usage summary ([`Resolved`] is the one
//! predicate of both), by an exclusive keyset on `(at_ns, request_id)`: the page after the one
//! that ended at a row starts below that row, whatever was recorded or rolled up meanwhile, and
//! nothing but the page is held in memory. The cursor that names the keyset is issued here and
//! kept in a small table, bound to the conditions it was issued for.
use super::{
    CurrentPricer, DiagnosticsRead, Resolved, add_request, first_day, first_line,
    usage::{rate, request_ms},
};
use crate::queries::{error, storage_error, text};
use recorder::pricing::UsagePricing;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Mutex, PoisonError},
};
use storage::{
    Database,
    usage::{UsageRequestPageQuery, UsageRequestRow, UsageStatus},
};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    ids::{PageCursor, RunId, ThreadId},
    namespaces::diagnostics::{
        CurrentCost, UsageContextSource, UsageFilter, UsageRange, UsageRequestContext,
        UsageRequestEvent, UsageRequestPage, UsageRequestStatus, UsageTotals,
    },
};

/// Cursors the core keeps; the oldest is forgotten first, and an unknown one is a `Conflict`.
const MAX_CURSORS: usize = 256;

struct Issued {
    token: String,
    conditions: [u8; 32],
    resume: Resume,
}

/// Where the page after another one starts: below this row, in the period of the day the first
/// page was read on. A page read after midnight would otherwise count another period and
/// skip the rows the first day still holds.
#[derive(Clone)]
pub(super) struct Resume {
    pub at_ns: i64,
    pub request_id: String,
    /// The local day the period is counted from (`YYYY-MM-DD`).
    pub today: String,
}

/// The cursors handed out, newest last. Memory only: none survives a restart.
#[derive(Default)]
pub(super) struct Cursors(Mutex<VecDeque<Issued>>);

impl Cursors {
    /// The keyset and the day a cursor stands for.
    ///
    /// # Errors
    /// `Conflict` for a cursor this table did not issue (or no longer holds) or one that was
    /// issued for other conditions.
    pub(super) fn resolve(
        &self,
        cursor: &PageCursor,
        conditions: &[u8; 32],
    ) -> Result<Resume, WorkbenchError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|issued| issued.token == cursor.as_str() && issued.conditions == *conditions)
            .map(|issued| issued.resume.clone())
            .ok_or_else(|| {
                error(
                    ErrorCode::Conflict,
                    "unknown page cursor or wrong query: read the first page again",
                )
            })
    }

    fn issue(&self, conditions: [u8; 32], row: &UsageRequestRow, today: &str) -> PageCursor {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut issued = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        issued.push_back(Issued {
            token: token.clone(),
            conditions,
            resume: Resume {
                at_ns: row.record.at_ns,
                request_id: row.record.request_id.clone(),
                today: today.to_owned(),
            },
        });
        while issued.len() > MAX_CURSORS {
            issued.pop_front();
        }
        PageCursor::new(token).expect("a simple uuid is a valid cursor")
    }
}

/// What one page asks for.
pub(super) struct Ask {
    pub range: UsageRange,
    pub filter: UsageFilter,
    pub run: Option<RunId>,
    pub status: UsageRequestStatus,
    pub limit: usize,
    /// Where the page before ended, and the day its period was counted on; none for the first page.
    pub before: Option<Resume>,
    /// The digest of the conditions, which the cursor of the next page is bound to.
    pub conditions: [u8; 32],
}

/// Reads one page.
///
/// # Errors
/// The database cannot be read.
pub(super) fn read(
    database: &Database,
    ask: &Ask,
    pricing: &UsagePricing,
    cursors: &Cursors,
) -> Result<DiagnosticsRead, WorkbenchError> {
    let clock = database.usage_local_clock().map_err(storage_error)?;
    // The first page counts the period up to today; the pages after it keep that day.
    let today = ask
        .before
        .as_ref()
        .map_or(clock.today.as_str(), |resume| resume.today.as_str());
    let from = first_day(ask.range, today).unwrap_or_else(|| "0000-01-01".to_owned());
    let resolved = Resolved::new(database, &ask.filter, today)?;
    let runs = resolved.thread_runs();
    let mut query = UsageRequestPageQuery {
        from_day: resolved.first_day(&from),
        to_day: today,
        run_id: ask.run.as_ref().map(RunId::as_str),
        run_ids: runs.as_deref(),
        failed_only: ask.status == UsageRequestStatus::Failed,
        before: ask
            .before
            .as_ref()
            .map(|resume| (resume.at_ns, resume.request_id.as_str())),
        limit: ask.limit,
        ..UsageRequestPageQuery::default()
    };
    resolved.narrow(&mut query);
    let (rows, more) = database
        .usage_requests_page(&query)
        .map_err(storage_error)?;
    let mut pricer = CurrentPricer::new(pricing);
    let mut threads = ThreadOf::new(database, ask.filter.thread.as_ref());
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let thread = threads.of(row.record.run_id.as_deref())?;
        items.push(event_of(row, thread, &mut pricer));
    }
    let next_cursor = rows
        .last()
        .filter(|_| more)
        .map(|last| cursors.issue(ask.conditions, last, today));
    Ok(DiagnosticsRead::UsageRequests(Box::new(UsageRequestPage {
        items,
        next_cursor,
    })))
}

/// The thread of each request, by the run it ran in. A chosen thread names its own rows; any
/// other is resolved by the ownership of the run (the one the thread filter and the thread
/// usage use), not by the ledger's attribution table, which the runtime does not fill.
struct ThreadOf<'a> {
    database: &'a Database,
    chosen: Option<&'a ThreadId>,
    known: BTreeMap<String, Option<ThreadId>>,
}

impl<'a> ThreadOf<'a> {
    fn new(database: &'a Database, chosen: Option<&'a ThreadId>) -> Self {
        Self {
            database,
            chosen,
            known: BTreeMap::new(),
        }
    }

    fn of(&mut self, run: Option<&str>) -> Result<Option<ThreadId>, WorkbenchError> {
        if let Some(chosen) = self.chosen {
            return Ok(Some(chosen.clone()));
        }
        let Some(run) = run else {
            return Ok(None);
        };
        if let Some(found) = self.known.get(run) {
            return Ok(found.clone());
        }
        let thread = self
            .database
            .resolve_thread_of_run(run)
            .map_err(storage_error)?
            .and_then(|id| ThreadId::new(id).ok());
        self.known.insert(run.to_owned(), thread.clone());
        Ok(thread)
    }
}

/// The context a request ran with: the occupancy the provider reported, or else the input
/// of a successful request whose usage was reported (the cached part included). Never a
/// placeholder zero.
fn context_of(row: &UsageRequestRow) -> Option<UsageRequestContext> {
    let record = &row.record;
    if let Some(tokens) = record.context_tokens {
        return Some(UsageRequestContext {
            tokens,
            source: UsageContextSource::ProviderContext,
        });
    }
    (record.status == UsageStatus::Ok && record.usage_reported).then_some(UsageRequestContext {
        tokens: record.input_tokens,
        source: UsageContextSource::ReportedInput,
    })
}

fn event_of<'a>(
    row: &'a UsageRequestRow,
    thread: Option<ThreadId>,
    pricer: &mut CurrentPricer<'a>,
) -> UsageRequestEvent {
    let record = &row.record;
    let failed = record.status == UsageStatus::Failed;
    // A failed attempt used nothing it could report: the recorder leaves placeholder zeros
    // (flagged as reported) and no cost, which are not a measured zero.
    let usage_reported = record.usage_reported && !failed;
    let mut usage = UsageTotals::default();
    add_request(&mut usage, row);
    if failed {
        usage.unreported_requests = 1;
        usage.current = Some(CurrentCost::default());
    } else {
        usage.current = Some(pricer.request(row));
    }
    let name = |value: &str| first_line(value, 256);
    let optional = |value: &Option<String>| value.as_deref().map(name);
    UsageRequestEvent {
        request_id: text(&record.request_id, 128),
        at_ms: u64::try_from(record.at_ns / 1_000_000).unwrap_or_default(),
        local_time: format!("{} {}", row.day, row.time),
        thread,
        run: record.run_id.as_deref().and_then(|id| RunId::new(id).ok()),
        provider: name(&record.provider),
        profile: optional(&record.profile),
        model: name(&record.model),
        role: optional(&record.role),
        purpose: optional(&record.purpose),
        failed,
        failure: optional(&record.failure),
        finish_reason: optional(&record.finish_reason),
        service_tier: optional(&record.service_tier),
        usage_reported,
        reasoning_tokens: record.reasoning_tokens,
        ttft_ms: record.ttft_ms,
        duration_ms: record.duration_ms,
        tokens_per_second_x10: request_ms(record)
            .filter(|_| usage_reported)
            .and_then(|ms| rate(u128::from(record.output_tokens), u128::from(ms))),
        context: context_of(row),
        usage,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{day_label, day_number};
    use super::*;
    use storage::usage::UsageRequestRecord;

    const DAY_NS: i64 = 86_400 * 1_000_000_000;

    fn record(id: &str, at_ns: i64) -> UsageRequestRecord {
        UsageRequestRecord {
            request_id: id.into(),
            at_ns,
            provider: "main".into(),
            profile: None,
            model: "model".into(),
            run_id: None,
            parent_run_id: None,
            role: None,
            purpose: None,
            status: UsageStatus::Ok,
            failure: None,
            finish_reason: None,
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            ttft_ms: None,
            generation: None,
            context_tokens: None,
            duration_ms: 1,
            cost_usd: Some(0.0),
            usage_reported: true,
            service_tier: None,
        }
    }

    fn ask(range: UsageRange, before: Option<Resume>, limit: usize) -> Ask {
        Ask {
            range,
            filter: UsageFilter::default(),
            run: None,
            status: UsageRequestStatus::All,
            limit,
            before,
            conditions: [7; 32],
        }
    }

    fn ids(read: DiagnosticsRead) -> (Vec<String>, Option<PageCursor>) {
        let DiagnosticsRead::UsageRequests(page) = read else {
            panic!("a page was expected");
        };
        (
            page.items
                .iter()
                .map(|item| item.request_id.clone())
                .collect(),
            page.next_cursor,
        )
    }

    // Given: more cursors than the core holds, or a core that restarted (a new table)
    // Then: the oldest cursor and any cursor of the earlier table are a Conflict, the newest
    //       still resolves
    #[test]
    fn a_forgotten_cursor_is_a_conflict() {
        let row = |id: &str| UsageRequestRow {
            record: record(id, 1),
            thread_id: None,
            project_id: None,
            day: "2026-01-01".into(),
            time: "00:00:00".into(),
        };
        let cursors = Cursors::default();
        let first = cursors.issue([1; 32], &row("first"), "2026-01-01");
        let mut last = first.clone();
        for n in 0..MAX_CURSORS {
            last = cursors.issue([1; 32], &row(&format!("r{n}")), "2026-01-01");
        }
        assert_eq!(
            cursors.resolve(&first, &[1; 32]).err().map(|e| e.code),
            Some(ErrorCode::Conflict),
            "the oldest cursor was forgotten"
        );
        assert!(cursors.resolve(&last, &[1; 32]).is_ok());
        assert_eq!(
            Cursors::default()
                .resolve(&last, &[1; 32])
                .err()
                .map(|e| e.code),
            Some(ErrorCode::Conflict),
            "a restarted core holds none"
        );
    }

    // Given: the first page of "Today" was read two days ago, and its cursor is used now
    // When: the next page is read / Then: it counts the day the first page counted, so the
    //       rows that day still holds are not skipped and today's rows are not mixed in;
    //       the cursor it issues keeps that day too
    #[test]
    fn a_cursor_keeps_the_day_its_first_page_counted_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.db");
        let store = storage::Storage::open(storage::StorageConfig {
            db_path: path.clone(),
            usage_retention_days: 365,
            ..Default::default()
        })
        .unwrap();
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let then = now - 2 * DAY_NS;
        let writer = store.handle();
        writer
            .record_usage_requests(vec![
                record("today", now),
                record("then-3", then),
                record("then-2", then - 1),
                record("then-1", then - 2),
            ])
            .unwrap();
        writer.flush_usage_now().unwrap();
        let database = Database::open_read_only(&path).unwrap();
        let clock = database.usage_local_clock().unwrap();
        let base = day_label(day_number(&clock.today).unwrap() - 2);
        let pricing = UsagePricing::default();
        let cursors = Cursors::default();

        let (listed, _) = ids(read(
            &database,
            &ask(UsageRange::Today, None, 50),
            &pricing,
            &cursors,
        )
        .unwrap());
        assert_eq!(listed, ["today"], "read today, the first page counts today");

        let resume = Resume {
            at_ns: then + 1,
            request_id: "after-then-3".into(),
            today: base.clone(),
        };
        let (listed, next) = ids(read(
            &database,
            &ask(UsageRange::Today, Some(resume.clone()), 2),
            &pricing,
            &cursors,
        )
        .unwrap());
        assert_eq!(
            listed,
            ["then-3", "then-2"],
            "the period is the cursor's day, not today"
        );
        let cursor = next.expect("one row is left");
        let resumed = cursors.resolve(&cursor, &[7; 32]).unwrap();
        assert_eq!(resumed.today, base, "the next cursor keeps the day");
        let (listed, next) = ids(read(
            &database,
            &ask(UsageRange::Today, Some(resumed), 2),
            &pricing,
            &cursors,
        )
        .unwrap());
        assert_eq!(listed, ["then-1"]);
        assert!(next.is_none());
    }
}
