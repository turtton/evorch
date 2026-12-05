//! The request trend of the run the Context view shows: the newest page of its retained
//! requests (`list_usage_requests` with the run), from which the context size the provider
//! measured and the chart of it over time are made.
//!
//! Only the newest page is read, at most [`PAGE`] requests: no older page is asked for, and the
//! chart says how many requests it draws and which period they cover. The read does not repeat
//! by itself; a notice that the run recorded requests says so, and Refresh reads it again.
use workbench_protocol::{
    ids::RunId,
    limits::MAX_PAGE_SIZE,
    namespaces::diagnostics::{
        GetUsageRequests, UsageChange, UsageContextSource, UsageFilter, UsageRange,
        UsageRequestEvent, UsageRequestPage, UsageRequestStatus,
    },
    operation::OperationView,
    queries::PageRequest,
};

use super::read::{Phase, Read};
use crate::panes::usage_widgets::{PointKind, TrendPoint};

/// How many of the newest requests the trend reads.
pub(super) const PAGE: u32 = MAX_PAGE_SIZE;

/// The context size of the latest request of the conversation that reported one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Measured {
    pub tokens: u64,
    pub source: UsageContextSource,
    /// When the request ended, on the ledger's local clock.
    pub time: String,
}

/// What the requests read say, for the screen to draw.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Summary {
    pub measured: Option<Measured>,
    /// The requests of the conversation that reported a context size, oldest first.
    pub points: Vec<TrendPoint>,
    /// Requests read.
    pub read: usize,
    /// Requests read that are not the conversation's (a title, a routing choice): their size
    /// is not the conversation's.
    pub auxiliary: usize,
    /// Requests of the conversation that reported no context size.
    pub unreported: usize,
    /// Older requests than the ones read are retained.
    pub older: bool,
    /// The local time of the oldest and of the newest request read.
    pub period: Option<(String, String)>,
}

/// A request of the conversation, as the run's latest-request figures count one: the run's own
/// model requests, not the side requests it makes (a title, a routing choice).
fn conversation(event: &UsageRequestEvent) -> bool {
    matches!(event.purpose.as_deref(), None | Some("agent"))
}

#[derive(Default)]
pub(super) struct RunTrend {
    read: Read,
    request: Option<GetUsageRequests>,
    rows: Vec<UsageRequestEvent>,
    older: bool,
    stale: bool,
    due: bool,
}

impl RunTrend {
    pub(super) fn phase(&self) -> &Phase {
        self.read.phase()
    }

    pub(super) fn generation(&self) -> u64 {
        self.read.generation()
    }

    pub(super) fn stale(&self) -> bool {
        self.stale
    }

    /// Whether the run asked for is the one the rows are of.
    pub(super) fn run(&self) -> Option<&RunId> {
        self.request
            .as_ref()
            .and_then(|request| request.run.as_ref())
    }

    /// Drops what was read and what was asked: nothing of an earlier run is shown.
    pub(super) fn forget(&mut self) {
        self.read.forget();
        self.request = None;
        self.rows.clear();
        self.older = false;
        self.stale = false;
        self.due = false;
    }

    /// Starts the read of the newest page of `run`'s requests, whatever the period.
    pub(super) fn begin(&mut self, run: RunId) -> GetUsageRequests {
        self.forget();
        let request = GetUsageRequests {
            operation_id: self.read.begin("diagnostics-run-trend"),
            range: UsageRange::AllTime,
            filter: UsageFilter::default(),
            run: Some(run),
            status: UsageRequestStatus::All,
            page: PageRequest {
                cursor: None,
                limit: PAGE,
            },
        };
        self.request = Some(request.clone());
        request
    }

    /// The same question again, once its operation settled.
    pub(super) fn ask_again(&mut self) -> Option<GetUsageRequests> {
        if self.read.take_ask_again() {
            return self.request.clone();
        }
        None
    }

    /// A failed read is read again from the screen's Retry.
    pub(super) fn retry(&mut self) {
        self.due = true;
    }

    pub(super) fn take_retry(&mut self) -> Option<RunId> {
        std::mem::take(&mut self.due)
            .then(|| self.run().cloned())
            .flatten()
    }

    pub(super) fn event(&mut self, view: &OperationView) {
        self.read.event(view);
    }

    /// Requests were recorded: the ones read are not the newest any more when they were the
    /// run's.
    pub(super) fn notice(&mut self, change: &UsageChange) {
        let Some(run) = self.run() else {
            return;
        };
        if change.all_runs || change.runs.contains(run) {
            self.stale = *self.read.phase() == Phase::Ready || !self.rows.is_empty();
        }
    }

    pub(super) fn adopt(
        &mut self,
        generation: u64,
        operation: &OperationView,
        data: Option<UsageRequestPage>,
    ) {
        if self.read.is_applied(generation) {
            return;
        }
        if let Some(page) = self.read.accept(generation, operation, data) {
            self.older = page.next_cursor.is_some();
            self.rows = page.items;
            self.stale = false;
        }
    }

    pub(super) fn fail(&mut self, generation: u64, text: String) {
        self.read.fail(generation, text);
    }

    pub(super) fn summary(&self) -> Summary {
        let mut summary = Summary {
            read: self.rows.len(),
            older: self.older,
            ..Summary::default()
        };
        // The newest page lists newest first.
        for event in &self.rows {
            if !conversation(event) {
                summary.auxiliary += 1;
                continue;
            }
            let Some(context) = event.context else {
                summary.unreported += 1;
                continue;
            };
            if summary.measured.is_none() {
                summary.measured = Some(Measured {
                    tokens: context.tokens,
                    source: context.source,
                    time: event.local_time.clone(),
                });
            }
            summary.points.push(TrendPoint {
                tokens: context.tokens,
                kind: match (event.failed, context.source) {
                    (true, _) => PointKind::Failed,
                    (false, UsageContextSource::ProviderContext) => PointKind::ProviderContext,
                    (false, UsageContextSource::ReportedInput) => PointKind::ReportedInput,
                },
                time: event.local_time.clone(),
            });
        }
        summary.points.reverse();
        if let (Some(newest), Some(oldest)) = (self.rows.first(), self.rows.last()) {
            summary.period = Some((oldest.local_time.clone(), newest.local_time.clone()));
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use workbench_protocol::{
        ids::PageCursor,
        namespaces::diagnostics::UsageRequestEvent,
        operation::{OperationState, OperationView},
        wire::Revision,
    };

    fn row(
        id: &str,
        purpose: Option<&str>,
        context: Option<(u64, &str)>,
        failed: bool,
    ) -> UsageRequestEvent {
        let mut value = json!({
            "request_id": id, "at_ms": 1u64, "local_time": format!("12:00:{id}"),
            "provider": "p", "model": "m", "failed": failed, "duration_ms": 1, "usage_reported": !failed,
            "usage": {"requests": 1, "failed": u8::from(failed), "input_tokens": 1,
                "output_tokens": 1, "cache_read_tokens": 0, "cache_write_tokens": 0,
                "reasoning_tokens": 0, "recorded_cost_micro_usd": 0, "unpriced_tokens": 0,
                "unreported_requests": 0}});
        if let Some(purpose) = purpose {
            value["purpose"] = json!(purpose);
        }
        if let Some((tokens, source)) = context {
            value["context"] = json!({"tokens": tokens, "source": source});
        }
        serde_json::from_value(value).unwrap()
    }

    fn read(rows: Vec<UsageRequestEvent>, older: bool) -> RunTrend {
        let mut trend = RunTrend::default();
        let request = trend.begin(RunId::new("run-1").unwrap());
        assert_eq!(request.run.as_ref().map(RunId::as_str), Some("run-1"));
        assert_eq!(request.page.limit, MAX_PAGE_SIZE);
        assert!(request.page.cursor.is_none() && request.filter.is_empty());
        let operation = OperationView {
            operation_id: request.operation_id,
            state: OperationState::Ready,
            revision: Revision(1),
            result: None,
        };
        let next_cursor = older.then(|| PageCursor::new("c").unwrap());
        trend.adopt(
            trend.generation(),
            &operation,
            Some(UsageRequestPage {
                items: rows,
                next_cursor,
            }),
        );
        trend
    }

    // Given: a newest-first page with a title request, a request without a context size and
    //        two of the conversation
    // When: it is summarised
    // Then: the newest conversation request with a size is the measured one with its source
    //       and time, side requests never are, and the left-out requests are counted
    #[test]
    fn the_measured_size_is_the_newest_conversation_request_that_reported_one() {
        let summary = read(
            vec![
                row(
                    "05",
                    Some("title"),
                    Some((9_999, "provider_context")),
                    false,
                ),
                row("04", None, None, false),
                row("03", Some("agent"), Some((70_000, "reported_input")), false),
                row("02", None, Some((60_000, "provider_context")), true),
            ],
            true,
        )
        .summary();
        let measured = summary.measured.expect("a size was measured");
        assert_eq!(measured.tokens, 70_000);
        assert_eq!(measured.source, UsageContextSource::ReportedInput);
        assert_eq!(measured.time, "12:00:03");
        assert_eq!(
            (summary.read, summary.auxiliary, summary.unreported),
            (4, 1, 1)
        );
        assert!(summary.older);
        assert_eq!(summary.period, Some(("12:00:02".into(), "12:00:05".into())));
        let points: Vec<_> = summary.points.iter().map(|point| point.tokens).collect();
        assert_eq!(
            points,
            [60_000, 70_000],
            "oldest first, side requests left out"
        );
        assert_eq!(summary.points[0].kind, PointKind::Failed);
    }

    // Given: no request that reported a context size / Then: nothing is measured, not zero
    #[test]
    fn without_a_reported_size_nothing_is_measured() {
        let summary = read(vec![row("01", None, None, false)], false).summary();
        assert!(summary.measured.is_none() && summary.points.is_empty());
        assert_eq!(summary.unreported, 1);
        assert!(read(Vec::new(), false).summary().period.is_none());
    }

    // Given: a read run / When: a notice names that run, then another
    // Then: only its own run's rows are marked as older than the ledger
    #[test]
    fn a_notice_of_another_run_leaves_the_read_alone() {
        let mut trend = read(vec![row("01", None, None, false)], false);
        let change = |runs: Vec<RunId>| UsageChange {
            runs,
            all_runs: false,
        };
        trend.notice(&change(vec![RunId::new("run-2").unwrap()]));
        assert!(!trend.stale());
        trend.notice(&change(vec![RunId::new("run-1").unwrap()]));
        assert!(trend.stale());
    }
}
