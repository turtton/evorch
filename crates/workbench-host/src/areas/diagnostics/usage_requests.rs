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
    collections::VecDeque,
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
        UsageContextSource, UsageFilter, UsageRange, UsageRequestContext, UsageRequestEvent,
        UsageRequestPage, UsageRequestStatus, UsageTotals,
    },
};

/// Cursors the core keeps; the oldest is forgotten first, and an unknown one is a `Conflict`.
const MAX_CURSORS: usize = 256;

struct Issued {
    token: String,
    conditions: [u8; 32],
    at_ns: i64,
    request_id: String,
}

/// The cursors handed out, newest last. Memory only: none survives a restart.
#[derive(Default)]
pub(super) struct Cursors(Mutex<VecDeque<Issued>>);

impl Cursors {
    /// The keyset a cursor stands for.
    ///
    /// # Errors
    /// `Conflict` for a cursor this table did not issue (or no longer holds) or one that was
    /// issued for other conditions.
    pub(super) fn resolve(
        &self,
        cursor: &PageCursor,
        conditions: &[u8; 32],
    ) -> Result<(i64, String), WorkbenchError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|issued| issued.token == cursor.as_str() && issued.conditions == *conditions)
            .map(|issued| (issued.at_ns, issued.request_id.clone()))
            .ok_or_else(|| {
                error(
                    ErrorCode::Conflict,
                    "unknown page cursor or wrong query: read the first page again",
                )
            })
    }

    fn issue(&self, conditions: [u8; 32], row: &UsageRequestRow) -> PageCursor {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut issued = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        issued.push_back(Issued {
            token: token.clone(),
            conditions,
            at_ns: row.record.at_ns,
            request_id: row.record.request_id.clone(),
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
    /// The row the page before ended at.
    pub before: Option<(i64, String)>,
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
    let from = first_day(ask.range, &clock.today).unwrap_or_else(|| "0000-01-01".to_owned());
    let resolved = Resolved::new(database, &ask.filter, &clock.today)?;
    let runs = resolved.thread_runs();
    let mut query = UsageRequestPageQuery {
        from_day: resolved.first_day(&from),
        to_day: &clock.today,
        run_id: ask.run.as_ref().map(RunId::as_str),
        run_ids: runs.as_deref(),
        failed_only: ask.status == UsageRequestStatus::Failed,
        before: ask
            .before
            .as_ref()
            .map(|(at_ns, request_id)| (*at_ns, request_id.as_str())),
        limit: ask.limit,
        ..UsageRequestPageQuery::default()
    };
    resolved.narrow(&mut query);
    let (rows, more) = database
        .usage_requests_page(&query)
        .map_err(storage_error)?;
    let mut pricer = CurrentPricer::new(pricing);
    let items = rows.iter().map(|row| event_of(row, &mut pricer)).collect();
    let next_cursor = rows
        .last()
        .filter(|_| more)
        .map(|last| cursors.issue(ask.conditions, last));
    Ok(DiagnosticsRead::UsageRequests(Box::new(UsageRequestPage {
        items,
        next_cursor,
    })))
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

fn event_of<'a>(row: &'a UsageRequestRow, pricer: &mut CurrentPricer<'a>) -> UsageRequestEvent {
    let record = &row.record;
    let mut usage = UsageTotals::default();
    add_request(&mut usage, row);
    usage.current = Some(pricer.request(row));
    let name = |value: &str| first_line(value, 256);
    let optional = |value: &Option<String>| value.as_deref().map(name);
    UsageRequestEvent {
        request_id: text(&record.request_id, 128),
        at_ms: u64::try_from(record.at_ns / 1_000_000).unwrap_or_default(),
        local_time: format!("{} {}", row.day, row.time),
        thread: row
            .thread_id
            .as_deref()
            .and_then(|id| ThreadId::new(id).ok()),
        run: record.run_id.as_deref().and_then(|id| RunId::new(id).ok()),
        provider: name(&record.provider),
        profile: optional(&record.profile),
        model: name(&record.model),
        role: optional(&record.role),
        purpose: optional(&record.purpose),
        failed: record.status == UsageStatus::Failed,
        failure: optional(&record.failure),
        finish_reason: optional(&record.finish_reason),
        service_tier: optional(&record.service_tier),
        usage_reported: record.usage_reported,
        reasoning_tokens: record.reasoning_tokens,
        ttft_ms: record.ttft_ms,
        duration_ms: record.duration_ms,
        tokens_per_second_x10: request_ms(record)
            .and_then(|ms| rate(u128::from(record.output_tokens), u128::from(ms))),
        context: context_of(row),
        usage,
    }
}
