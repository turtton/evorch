//! Host service of the `lanes` area: lane listings and details, and the human
//! action that delivers a lead's held notices again.
//!
//! The lane ledger is the source of truth. A lane's state is read from it on
//! every query; an event only names the lane that changed, and the summary it
//! carries is read from the ledger at publication, so an event that arrives
//! late can never move a client back to an older state. Closing or continuing
//! a lane has no gate of its own here, and a Ready is shown against the brief
//! revision the lane had received when it reported.
use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use event_bus::RecvError;
use event_bus::lane::{
    LaneAttentionAction as StoredAction, LaneAttentionItem as StoredItem,
    LaneAttentionKind as StoredKind, LaneCloseKind as StoredCloseKind, LaneOperationError,
    LanePolicy, LaneReadyState as StoredReady, LaneStatus, QuestionResponder, WithdrawalCause,
};
use event_bus::{AgentRunPhase, EventKind, LedgerEvent};
use runtime::AgentRuntime;
use sha2::{Digest, Sha256};
use storage::lane_control::{
    LANE_ATTENTION_GROUP_ITEMS, LEAD_ATTENTION_PAGE_ITEM_TARGET, LEAD_ATTENTION_PAGE_LANES,
    LaneAttentionGroup as StoredGroup, LaneAttentionSource as StoredSource,
};
use storage::lane_delivery as stored;
use storage::lanes::LaneRecord;
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::{QuestionId, RunId, ThreadId};
use workbench_protocol::lane_attention::{
    LaneAttentionAction, LaneAttentionCursor, LaneAttentionGroup, LaneAttentionItem,
    LaneAttentionItemId, LaneAttentionKind, LaneAttentionSource, LaneEpisodeId, LaneId,
    LaneNudgeState, LaneQuestionCapacity, LaneQuestionResponder, LaneReadyState,
    LaneStallClassification, LeadAttentionPage, MAX_LANE_ATTENTION_GROUP_ITEMS,
    MAX_LEAD_ATTENTION_LANES,
};
use workbench_protocol::lane_management::{
    LaneCloseRecordKind, LaneManagementPolicy, ManagedLanePolicy,
};
use workbench_protocol::namespaces::lanes::{
    LaneArtifactRevisionKind, LaneArtifactRevisionView, LaneAttentionBrief, LaneAttentionTag,
    LaneClosePreview, LaneClosePreviewReady, LaneCurrentClose, LaneDeliveriesResumed,
    LaneDeliveryView, LaneDetail, LaneNoticeIssue, LaneNoticeProblem, LaneNoticeReceipt,
    LaneNoticeState, LanePage, LaneReadyView, LaneRecordIssue, LaneRecordIssueKind,
    LaneReportRefView, LaneReportStatus, LaneReportView, LaneStartState, LaneSummary,
    LaneWithdrawalCause, LaneWithdrawalNotice, LaneWithdrawalRecord, ListLaneRecordIssues,
    ListLanes, ListLeadAttention, MAX_CLOSE_PREVIEW_ARTIFACT_REFS, MAX_CLOSE_PREVIEW_CRITERIA,
    MAX_CLOSE_PREVIEW_ITEM_BYTES, MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES, MAX_LANE_EVENT_THREADS,
    MAX_LANE_REPORT_REF_BYTES, MAX_LATEST_REPORT_PREVIEW_BYTES, MAX_UNREADABLE_LANES,
    ResumeLaneDeliveries, UnreadableLaneWithdrawalRecord, UnreadableLanes,
};
use workbench_protocol::namespaces::{LanesEvent, LanesQuery, LanesReply};
use workbench_protocol::queries::{Query, QueryReply};
use workbench_protocol::views::Page;
use workbench_protocol::wire::{Revision, Sequence, UnixMillis};

use super::{AreaHandles, ProjectionSource};
use crate::bootstrap::BootstrapError;
use crate::queries::{Pager, error, revision, storage_error, text};
use crate::refs::{RefRead, ReportRefs};

/// The `lanes` service, reached from `ingress/namespaces/lanes.rs` as
/// `self.areas.lanes`.
#[derive(Default)]
pub struct LanesArea {
    runtime: Option<AgentRuntime>,
    pager: Pager,
}

impl LanesArea {
    pub(super) fn new(handles: &AreaHandles) -> Result<Self, BootstrapError> {
        let source = handles.source("lanes")?;
        let area = Self::with_runtime(handles.runtime.clone());
        let runtime = handles.runtime.clone();
        let mut events = handles.bus.subscribe();
        // Subscribed first, so a change during the read is still announced; the leads the
        // ledger names now are the ones the first change after a restart has left.
        let mut leads = announced_leads(&runtime);
        handles
            .tasks
            .spawn("lanes-events", move |mut stop| async move {
                loop {
                    let event = tokio::select! {
                        () = stop.stopped() => break,
                        event = events.recv() => event,
                    };
                    match event {
                        Ok(event) => publish_change(&runtime, &source, &mut leads, &event.kind),
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    }
                }
                Ok(())
            })
            .map_err(|error| BootstrapError::from(error.to_string()))?;
        Ok(area)
    }

    /// A service over `runtime` with no event task.
    pub fn with_runtime(runtime: AgentRuntime) -> Self {
        Self {
            runtime: Some(runtime),
            pager: Pager::default(),
        }
    }

    /// The detail of a lane up to the check of its report's artifact files.
    pub(crate) fn detail_parts(
        &self,
        lane_id: &LaneId,
        request: &mut RefRead<'_>,
    ) -> Result<(LaneDetail, Option<ReportRefs>), WorkbenchError> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| error(ErrorCode::NotFound, "the lanes service is not wired"))?;
        lane_detail(runtime, lane_id, request)
    }

    /// Answer a query of the lanes namespace that the lane management adapter
    /// does not.
    ///
    /// # Errors
    /// `NotFound` for an unknown lane, `Conflict` for a cursor of another query
    /// or snapshot.
    pub fn query(&self, query: &Query, q: &LanesQuery) -> Result<QueryReply, WorkbenchError> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| error(ErrorCode::NotFound, "the lanes service is not wired"))?;
        let reply = match q {
            LanesQuery::GetLaneManagement { .. } | LanesQuery::GetThreadLaneManagement { .. } => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "answered by lane management",
                ));
            }
            LanesQuery::ListLanes(list) => LanesReply::Lanes(self.list(runtime, query, list)?),
            // Reads artifact files, so the host prepares it with `prepare_ref_query`.
            LanesQuery::GetLane { .. } => {
                return Err(error(
                    ErrorCode::Internal,
                    "a lane detail runs outside the host lock",
                ));
            }
            LanesQuery::GetLaneClosePreview { lane_id } => {
                LanesReply::LaneClosePreview(Box::new(close_preview(runtime, lane_id)?))
            }
            LanesQuery::ListLeadAttention(q) => {
                LanesReply::LeadAttention(Box::new(lead_attention(runtime, q)?))
            }
            LanesQuery::ListLaneRecordIssues(list) => {
                LanesReply::LaneRecordIssues(self.record_issues(runtime, query, list)?)
            }
        };
        Ok(QueryReply::Lanes(reply))
    }

    fn list(
        &self,
        runtime: &AgentRuntime,
        query: &Query,
        list: &ListLanes,
    ) -> Result<LanePage, WorkbenchError> {
        let policy = list.policy.map(|policy| match policy {
            ManagedLanePolicy::Attached => LanePolicy::Attached,
            ManagedLanePolicy::Summary => LanePolicy::Summary,
        });
        let lead = list.lead_thread.as_str().to_owned();
        let (items, stored_unreadable) = runtime
            .with_storage_reader(|db| {
                // One snapshot for the records, their reports and closes: a relation and a
                // report of another commit are never paired.
                db.read_snapshot(|db| {
                    // A row that cannot be decoded is named in the warning, not listed, and no
                    // longer fails the whole list; the policy filter applies to decoded rows
                    // only.
                    let (mut records, unreadable) = if list.detached {
                        // The `policy` filter does not apply: every detached lane is Detached.
                        db.detached_lanes_for_lenient(&lead)?
                    } else {
                        let (mut managed, unreadable) = db.managed_lanes_lenient(&lead)?;
                        managed
                            .retain(|record| policy.is_none_or(|policy| record.policy == policy));
                        (managed, unreadable)
                    };
                    // Newest activity first, ties by lane id: a stable order for paging.
                    records.sort_by(|left, right| {
                        right
                            .last_activity_at_ns
                            .cmp(&left.last_activity_at_ns)
                            .then_with(|| left.lane_id.cmp(&right.lane_id))
                    });
                    let mut out = Vec::with_capacity(records.len());
                    for record in &records {
                        let (report, unreadable) = latest_report(db, record)?;
                        let close = current_close(db, record);
                        if let Some(summary) =
                            summary_of(record, report.as_ref(), unreadable, close)
                        {
                            out.push(summary);
                        }
                    }
                    Ok((out, unreadable))
                })
            })
            .map_err(storage_error)?
            .ok_or_else(|| error(ErrorCode::StorageUnavailable, "storage is unavailable"))?;
        let unreadable = unreadable_lanes(&stored_unreadable);
        let mut key = query.clone();
        if let Query::Lanes(LanesQuery::ListLanes(list)) = &mut key {
            list.page.cursor = None;
        }
        // Without a warning the revision is that of the items alone, as it always was; with
        // one, a change of the warning is a change of the listing (a cursor then goes stale).
        let revision = match &unreadable {
            None => revision(&items),
            Some(unreadable) => revision(&(&items, unreadable)),
        };
        let page = self.pager.page(
            &serde_json::to_string(&key).expect("serializable query"),
            &items,
            &list.page,
            revision,
        )?;
        let mut page = LanePage::from(page);
        if let Some(unreadable) = &unreadable {
            tracing::warn!(
                detached = list.detached,
                lane_ids = ?unreadable.lane_ids.iter().map(LaneId::as_str).collect::<Vec<_>>(),
                omitted = unreadable.omitted,
                "lanes could not be read and are left out of the list"
            );
        }
        page.unreadable_lanes = unreadable;
        Ok(page)
    }

    /// The notices of one thread that have a problem, then its withdrawal records, read from
    /// one snapshot. The revision is
    /// that of the whole listing, so a cursor goes stale when any item changes.
    fn record_issues(
        &self,
        runtime: &AgentRuntime,
        query: &Query,
        list: &ListLaneRecordIssues,
    ) -> Result<Page<LaneRecordIssue>, WorkbenchError> {
        let thread = list.thread.as_str();
        let (rows, withdrawals) = runtime
            .with_storage_reader(|db| {
                db.read_snapshot(|db| {
                    Ok((
                        db.lane_record_issues(thread)?,
                        db.lane_withdrawal_records(thread)?,
                    ))
                })
            })
            .map_err(storage_error)?
            .ok_or_else(|| error(ErrorCode::StorageUnavailable, "storage is unavailable"))?;
        let mut reasons = BTreeMap::new();
        for row in &rows {
            *reasons
                .entry(format!("{:?}", row.problem))
                .or_insert(0_usize) += 1;
        }
        // Counts only: a damaged record's values never reach a log.
        tracing::debug!(
            issues = rows.len(),
            withdrawals = withdrawals.len(),
            ?reasons,
            "lane records listed"
        );
        let items: Vec<_> = rows
            .into_iter()
            .map(record_issue)
            .chain(withdrawals.into_iter().map(withdrawal_issue))
            .collect();
        let mut key = query.clone();
        if let Query::Lanes(LanesQuery::ListLaneRecordIssues(list)) = &mut key {
            list.page.cursor = None;
        }
        let revision = revision(&items);
        self.pager.page(
            &serde_json::to_string(&key).expect("serializable query"),
            &items,
            &list.page,
            revision,
        )
    }
}

/// One withdrawal record as the protocol carries it.
fn withdrawal_issue(row: stored::LaneWithdrawalRow) -> LaneRecordIssue {
    let (lane_id, issue) = match row {
        stored::LaneWithdrawalRow::Record {
            lane_id,
            withdrawn_instructions,
            cause,
            change_revision,
            recorded_at_ns,
            notice,
        } => (
            lane_id,
            LaneRecordIssueKind::InstructionsWithdrawn(LaneWithdrawalRecord {
                withdrawn_instructions: u32::try_from(withdrawn_instructions).unwrap_or(u32::MAX),
                cause: match cause {
                    WithdrawalCause::ManagementChange => LaneWithdrawalCause::ManagementChange,
                    WithdrawalCause::UpdateClosedLane => LaneWithdrawalCause::UpdateClosedLane,
                    WithdrawalCause::UpdateEarlierManagement => {
                        LaneWithdrawalCause::UpdateEarlierManagement
                    }
                },
                change_revision: Revision(change_revision),
                recorded_at: millis(recorded_at_ns),
                notice: match notice {
                    stored::LaneWithdrawalRowNotice::NotYet => LaneWithdrawalNotice::NotYet,
                    stored::LaneWithdrawalRowNotice::Sent => LaneWithdrawalNotice::Sent,
                    stored::LaneWithdrawalRowNotice::Unreachable { reason } => {
                        LaneWithdrawalNotice::Unreachable { reason }
                    }
                },
            }),
        ),
        stored::LaneWithdrawalRow::Unreadable { lane_id } => (
            lane_id,
            LaneRecordIssueKind::UnreadableWithdrawalRecord(UnreadableLaneWithdrawalRecord {}),
        ),
    };
    LaneRecordIssue {
        lane_id: lane_id.and_then(|id| LaneId::new(id).ok()),
        issue,
    }
}

/// One stored notice with a problem as the protocol carries it. A lane id that is not a valid
/// wire id is left out.
fn record_issue(row: stored::LaneRecordIssueRow) -> LaneRecordIssue {
    LaneRecordIssue {
        lane_id: row.lane_id.and_then(|id| LaneId::new(id).ok()),
        issue: LaneRecordIssueKind::Notice(LaneNoticeIssue {
            kind: row.kind,
            instruction_seq: row.instruction_seq.map(Sequence),
            reason: match row.problem {
                stored::LaneNoticeProblem::Unreadable => LaneNoticeProblem::Unreadable,
                stored::LaneNoticeProblem::UnknownKind => LaneNoticeProblem::UnknownKind,
                stored::LaneNoticeProblem::Mismatch => LaneNoticeProblem::Mismatch,
                stored::LaneNoticeProblem::StaleRevision => LaneNoticeProblem::StaleRevision,
                stored::LaneNoticeProblem::ReceiptConflict => LaneNoticeProblem::ReceiptConflict,
                stored::LaneNoticeProblem::ReceiptUnproven => LaneNoticeProblem::ReceiptUnproven,
            },
            state: match row.state {
                stored::LaneNoticeState::Pending => LaneNoticeState::Pending,
                stored::LaneNoticeState::Acknowledged => LaneNoticeState::Acknowledged,
                stored::LaneNoticeState::Retired => LaneNoticeState::Retired,
                stored::LaneNoticeState::Withdrawn => LaneNoticeState::Withdrawn,
                stored::LaneNoticeState::Unknown => LaneNoticeState::Unknown,
            },
            receipt: match row.receipt {
                stored::LaneNoticeReceipt::NotReceived => LaneNoticeReceipt::NotReceived,
                stored::LaneNoticeReceipt::Received => LaneNoticeReceipt::Received,
                stored::LaneNoticeReceipt::ReceivedUnproven => LaneNoticeReceipt::ReceivedUnproven,
            },
            holds_back_instructions: row.holds_back_instructions,
        }),
    }
}

/// The warning of a list as the protocol carries it: the lanes storage named, each also a
/// valid wire id (one that is not is only counted), at most [`MAX_UNREADABLE_LANES`]. `None`
/// when every lane could be read.
fn unreadable_lanes(stored: &storage::lanes::UnreadableLanes) -> Option<UnreadableLanes> {
    if stored.is_empty() {
        return None;
    }
    let mut omitted = stored.omitted;
    let mut lane_ids = Vec::new();
    for id in &stored.lane_ids {
        match LaneId::new(id.as_str()) {
            Ok(id) if lane_ids.len() < MAX_UNREADABLE_LANES => lane_ids.push(id),
            _ => omitted = omitted.saturating_add(1),
        }
    }
    Some(UnreadableLanes { lane_ids, omitted })
}

/// The runtime's source name for a delivery-visible state change (Stop, held notices, resume).
const DELIVERY_SOURCE: &str = "lane_delivery";

/// The lead each lane had when it was last announced, so that the next change tells the lead
/// it left even when the ledger has moved on to another lead by the time it is read.
pub type AnnouncedLeads = BTreeMap<String, ThreadId>;

/// The lead each lane has now, as the ledger names it: what a restarted host has not announced
/// yet, but every lane's next change must tell the lead it leaves.
pub fn announced_leads(runtime: &AgentRuntime) -> AnnouncedLeads {
    let rows = runtime
        .with_storage_reader(|db| db.managed_lane_leads())
        .ok()
        .flatten()
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(lane, lead)| Some((lane, ThreadId::new(lead).ok()?)))
        .collect()
}

/// The summaries a ledger or delivery event makes a `LaneChanged` for, each with the threads
/// that show it besides its own thread and current lead; empty for any other event. Read from
/// the ledger at publication, so a lane whose latest report cannot be read is still named, shown
/// as unreadable (#1899).
pub fn changed_summaries(
    runtime: &AgentRuntime,
    kind: &EventKind,
) -> Vec<(LaneSummary, Vec<ThreadId>)> {
    match kind {
        EventKind::Ledger(event) => {
            let lane_id = match event {
                LedgerEvent::LaneCreated { lane_id, .. }
                | LedgerEvent::LaneReportAppended { lane_id, .. }
                | LedgerEvent::LaneManagementChanged { lane_id, .. }
                | LedgerEvent::LaneBriefRevised { lane_id, .. } => lane_id,
                _ => return Vec::new(),
            };
            read_summaries(runtime, |db| Ok(db.lane(lane_id)?.into_iter().collect()))
        }
        // The delivery state of a lead (and of a lane's own thread) changed. The event carries
        // no state: every lane on either side is read again from the ledger.
        EventKind::Diagnostic(event) if event.source == DELIVERY_SOURCE => {
            let Some(thread) = event.thread_id.as_deref() else {
                return Vec::new();
            };
            read_summaries(runtime, |db| {
                // A row that does not decode must not hide the others; the list the client
                // reads on the change carries the warning for it.
                let (mut lanes, _) = db.managed_lanes_lenient(thread)?;
                lanes.extend(db.lane_by_thread(thread)?);
                Ok(lanes)
            })
        }
        _ => Vec::new(),
    }
}

fn publish_change(
    runtime: &AgentRuntime,
    source: &ProjectionSource,
    leads: &mut AnnouncedLeads,
    kind: &EventKind,
) {
    for (lane, mut also_for) in changed_summaries(runtime, kind) {
        let at_event = match kind {
            EventKind::Ledger(LedgerEvent::LaneManagementChanged { lead_thread_id, .. }) => {
                lead_thread_id
                    .as_deref()
                    .and_then(|thread| ThreadId::new(thread).ok())
            }
            _ => lane.lead_thread_id.clone(),
        };
        tell_leads(leads, &lane, at_event, &mut also_for);
        if let Err(error) =
            source.publish(UiEvent::Lanes(LanesEvent::LaneChanged { lane, also_for }))
        {
            tracing::warn!(?error.code, "lanes event was not published");
        }
    }
}

/// Adds to `also_for` the lead `lane` had at the event and the one it had at the previous
/// event, whichever the ledger names now: operations can run ahead of the events, and a lead
/// that was left would otherwise never hear of it.
pub fn tell_leads(
    leads: &mut AnnouncedLeads,
    lane: &LaneSummary,
    at_event: Option<ThreadId>,
    also_for: &mut Vec<ThreadId>,
) {
    let before = match &at_event {
        Some(lead) => leads.insert(lane.lane_id.as_str().to_owned(), lead.clone()),
        None => leads.remove(lane.lane_id.as_str()),
    };
    for thread in [before, at_event].into_iter().flatten() {
        if lane.lead_thread_id.as_ref() != Some(&thread) && !also_for.contains(&thread) {
            also_for.push(thread);
        }
    }
    also_for.truncate(MAX_LANE_EVENT_THREADS);
}

/// The summaries of the lanes `lanes` reads, each with the threads that show it besides its
/// own thread and current lead: the leads that find it again once detached (its origin and
/// its last lead, so the lead that just detached it hears of the detach).
fn read_summaries(
    runtime: &AgentRuntime,
    lanes: impl FnOnce(&storage::Database) -> Result<Vec<LaneRecord>, storage::StorageError>,
) -> Vec<(LaneSummary, Vec<ThreadId>)> {
    runtime
        .with_storage_reader(|db| {
            db.read_snapshot(|db| {
                let mut out = Vec::new();
                for record in lanes(db)? {
                    let (report, unreadable) = latest_report(db, &record)?;
                    let close = current_close(db, &record);
                    let also_for = db
                        .lane_finders(&record.lane_id)?
                        .iter()
                        .filter_map(|thread| ThreadId::new(thread).ok())
                        .collect();
                    out.extend(
                        summary_of(&record, report.as_ref(), unreadable, close)
                            .map(|summary| (summary, also_for)),
                    );
                }
                Ok(out)
            })
        })
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// The lane's present report, and whether it exists but cannot be read (#1880, #1899): that
/// lane alone is shown as unreadable, while a database failure stays an error.
fn latest_report(
    db: &storage::Database,
    lane: &LaneRecord,
) -> Result<(Option<event_bus::lane::LaneReport>, bool), storage::StorageError> {
    Ok(match db.lane_current_report_isolated(&lane.lane_id)? {
        Ok(report) => (report, false),
        Err(storage::lanes::LatestReportUnreadable) => (None, true),
    })
}

fn management_policy(policy: LanePolicy) -> LaneManagementPolicy {
    match policy {
        LanePolicy::Attached => LaneManagementPolicy::Attached,
        LanePolicy::Summary => LaneManagementPolicy::Summary,
        LanePolicy::Detached => LaneManagementPolicy::Detached,
    }
}

pub(crate) fn report_status(status: LaneStatus) -> LaneReportStatus {
    match status {
        LaneStatus::Working => LaneReportStatus::Working,
        LaneStatus::Waiting => LaneReportStatus::Waiting,
        LaneStatus::Blocked => LaneReportStatus::Blocked,
        LaneStatus::Ready => LaneReportStatus::Ready,
        LaneStatus::Failed => LaneReportStatus::Failed,
    }
}

fn millis(ns: i64) -> UnixMillis {
    UnixMillis((ns.max(0) / 1_000_000) as u64)
}

/// The close that stands for `lane`, as the ledger records it. Only a managed lane has one. A
/// close that cannot be read shows as absent here; the close preview and the close itself
/// answer with the ledger's own refusal.
fn current_close(db: &storage::Database, lane: &LaneRecord) -> Option<LaneCurrentClose> {
    if !lane.policy.is_managed() {
        return None;
    }
    db.current_lane_close(&lane.lane_id)
        .ok()
        .flatten()
        .as_ref()
        .and_then(close_mark)
}

fn close_mark(close: &event_bus::lane::LaneCloseResult) -> Option<LaneCurrentClose> {
    Some(LaneCurrentClose {
        close_id: close.close_id.clone(),
        kind: match close.kind {
            StoredCloseKind::LeadClosed => LaneCloseRecordKind::LeadClosed,
            StoredCloseKind::HumanClosed => LaneCloseRecordKind::HumanClosed,
            StoredCloseKind::Discarded => LaneCloseRecordKind::Discarded,
        },
        ready_seq: close.ready_seq.map(Sequence),
    })
}

fn summary_of(
    lane: &LaneRecord,
    report: Option<&event_bus::lane::LaneReport>,
    report_unreadable: bool,
    close: Option<LaneCurrentClose>,
) -> Option<LaneSummary> {
    let start = if lane.is_started() {
        LaneStartState::Started
    } else if lane.is_operator_stopped() {
        LaneStartState::OperatorStopped
    } else if lane.start_blocked_reason.is_some() {
        LaneStartState::StartBlocked
    } else {
        LaneStartState::NotStarted
    };
    let mut summary = LaneSummary {
        lane_id: LaneId::new(&lane.lane_id).ok()?,
        thread_id: ThreadId::new(&lane.thread_id).ok()?,
        lead_thread_id: lane
            .lead_thread_id
            .as_ref()
            .and_then(|lead| ThreadId::new(lead).ok()),
        policy: management_policy(lane.policy),
        management_revision: Revision(lane.management_revision),
        brief_revision: Revision(lane.brief_revision),
        objective_preview: text(&lane.brief.objective, 512),
        root_run: lane
            .root_run_id
            .as_ref()
            .and_then(|run| RunId::new(run).ok()),
        generation: Revision(lane.generation),
        start,
        last_activity_at: millis(lane.last_activity_at_ns),
        latest_report_status: report.map(|report| report_status(report.status)),
        latest_report_unreadable: report_unreadable,
        latest_report_seq: report.map(|report| Sequence(report.report_seq)),
        latest_report_preview: report
            .map(|report| text(&report.summary, MAX_LATEST_REPORT_PREVIEW_BYTES)),
        current_close: close,
        revision: Revision(0),
    };
    summary.revision = revision(&summary);
    Some(summary)
}

fn readiness(value: StoredReady) -> LaneReadyState {
    match value {
        StoredReady::NoEvidence => LaneReadyState::NoEvidence,
        StoredReady::Unreviewed => LaneReadyState::Unreviewed,
        StoredReady::ReviewInProgress => LaneReadyState::ReviewInProgress,
        StoredReady::ReviewRejected => LaneReadyState::ReviewRejected,
        StoredReady::ReviewIncomplete => LaneReadyState::ReviewIncomplete,
        StoredReady::AwaitingClose => LaneReadyState::AwaitingClose,
    }
}

fn action(value: StoredAction) -> LaneAttentionAction {
    match value {
        StoredAction::Answer => LaneAttentionAction::Answer,
        StoredAction::RouteToUser => LaneAttentionAction::RouteToUser,
        StoredAction::Continue => LaneAttentionAction::Continue,
        StoredAction::Inspect => LaneAttentionAction::Inspect,
        StoredAction::Verify => LaneAttentionAction::Verify,
        StoredAction::Close => LaneAttentionAction::Close,
        StoredAction::Resume => LaneAttentionAction::Resume,
    }
}

fn brief_tag(kind: &LaneAttentionKind) -> LaneAttentionTag {
    match kind {
        LaneAttentionKind::QuestionPending { .. } => LaneAttentionTag::QuestionPending,
        LaneAttentionKind::Blocked { .. } => LaneAttentionTag::Blocked,
        LaneAttentionKind::Failed { .. } => LaneAttentionTag::Failed,
        LaneAttentionKind::RestoreFailed { .. } => LaneAttentionTag::RestoreFailed,
        LaneAttentionKind::ReadyUnclosed { .. } => LaneAttentionTag::ReadyUnclosed,
        LaneAttentionKind::QuestionCapacityBlocked { .. } => {
            LaneAttentionTag::QuestionCapacityBlocked
        }
        LaneAttentionKind::WakeSuppressed { .. } => LaneAttentionTag::WakeSuppressed,
        LaneAttentionKind::StopPending { .. } => LaneAttentionTag::StopPending,
        LaneAttentionKind::Stall { .. } => LaneAttentionTag::Stall,
    }
}

const _: () = {
    assert!(LEAD_ATTENTION_PAGE_LANES == MAX_LEAD_ATTENTION_LANES);
    assert!(LANE_ATTENTION_GROUP_ITEMS == MAX_LANE_ATTENTION_GROUP_ITEMS);
    assert!(
        LEAD_ATTENTION_PAGE_ITEM_TARGET
            == workbench_protocol::lane_attention::LEAD_ATTENTION_PAGE_ITEM_TARGET
    );
};

/// Longest summary and evidence reference an attention item carries, in bytes.
const ATTENTION_TEXT_BYTES: usize = 256;
/// Most evidence references an attention item carries.
const ATTENTION_REFS: usize = 4;
/// Longest `failure_ref`; a longer one is never cut, because it names an episode.
const FAILURE_REF_BYTES: usize = 512;

/// The stored attention item as the wire carries it, or `None` when the wire cannot carry it
/// (an id it does not accept, a failure reference it would have to cut). Pure CPU: storage
/// calls it while it derives a group, because it decides what counts against the budget.
fn attention_item(item: &StoredItem) -> Option<LaneAttentionItem> {
    let thread = |id: &str| ThreadId::new(id).ok();
    let kind = match &item.kind {
        StoredKind::QuestionPending {
            question_id,
            responder,
            routing_revision,
        } => LaneAttentionKind::QuestionPending {
            question: QuestionId::new(question_id).ok()?,
            responder: match responder {
                QuestionResponder::User => LaneQuestionResponder::User,
                QuestionResponder::Lead { thread_id } => LaneQuestionResponder::Lead {
                    lead_thread: thread(thread_id)?,
                },
                _ => return None,
            },
            routing_revision: Revision(*routing_revision),
        },
        StoredKind::Blocked { report_seq } => LaneAttentionKind::Blocked {
            report_seq: Sequence(*report_seq),
        },
        StoredKind::Failed {
            report_seq,
            episode_id,
        } => LaneAttentionKind::Failed {
            report_seq: Sequence(*report_seq),
            episode: match episode_id {
                Some(episode) => Some(LaneEpisodeId::new(episode).ok()?),
                None => None,
            },
        },
        StoredKind::RestoreFailed {
            destination_thread_id,
            failure_ref,
            attempts,
            suppressed,
        } => {
            // The reference names the episode: it is kept whole or the item is refused.
            if text(failure_ref, FAILURE_REF_BYTES) != *failure_ref {
                return None;
            }
            LaneAttentionKind::RestoreFailed {
                destination_thread: thread(destination_thread_id)?,
                failure_ref: failure_ref.clone(),
                attempts: *attempts,
                suppressed: *suppressed,
            }
        }
        StoredKind::ReadyUnclosed {
            ready_seq,
            readiness: state,
        } => LaneAttentionKind::ReadyUnclosed {
            ready_seq: Sequence(*ready_seq),
            readiness: readiness(*state),
        },
        StoredKind::QuestionCapacityBlocked { capacity, limit } => {
            LaneAttentionKind::QuestionCapacityBlocked {
                capacity: match capacity {
                    event_bus::lane::LaneQuestionCapacity::Requester => {
                        LaneQuestionCapacity::Requester
                    }
                },
                limit: *limit,
            }
        }
        StoredKind::WakeSuppressed { guard_revision } => LaneAttentionKind::WakeSuppressed {
            guard_revision: Revision(*guard_revision),
        },
        StoredKind::StopPending {
            destination_thread_id,
            pending_count,
        } => LaneAttentionKind::StopPending {
            destination_thread: thread(destination_thread_id)?,
            pending_count: *pending_count,
        },
        StoredKind::Stall {
            episode_id,
            classification,
            nudge_state,
        } => LaneAttentionKind::Stall {
            episode: LaneEpisodeId::new(episode_id).ok()?,
            classification: stall_classification(*classification),
            nudge: nudge_state_of(*nudge_state),
        },
    };
    Some(LaneAttentionItem {
        id: LaneAttentionItemId::new(&item.id).ok()?,
        lane: LaneId::new(&item.lane_id).ok()?,
        lead_thread: thread(&item.lead_thread_id)?,
        management_revision: Revision(item.management_revision),
        revision: Revision(item.revision),
        kind,
        since: millis(item.since_at_ns),
        summary: text(&item.summary, ATTENTION_TEXT_BYTES),
        evidence_refs: item
            .evidence_refs
            .iter()
            .take(ATTENTION_REFS)
            .map(|reference| text(reference, ATTENTION_TEXT_BYTES))
            .collect(),
        available_actions: item.available_actions.iter().copied().map(action).collect(),
    })
}

fn stall_classification(
    value: event_bus::lane::LaneStallClassification,
) -> LaneStallClassification {
    use event_bus::lane::LaneStallClassification as Stored;
    match value {
        Stored::NoReport => LaneStallClassification::NoReport,
        Stored::WorkStalled => LaneStallClassification::WorkStalled,
        Stored::WaitingQuestion => LaneStallClassification::WaitingQuestion,
        Stored::SilentDone => LaneStallClassification::SilentDone,
        Stored::RestoreUnavailable => LaneStallClassification::RestoreUnavailable,
    }
}

fn nudge_state_of(value: event_bus::lane::LaneNudgeState) -> LaneNudgeState {
    use event_bus::lane::LaneNudgeState as Stored;
    match value {
        Stored::NotRequested => LaneNudgeState::NotRequested,
        Stored::Pending => LaneNudgeState::Pending,
        Stored::Accepted => LaneNudgeState::Accepted,
        Stored::Suppressed => LaneNudgeState::Suppressed,
        Stored::Obsolete => LaneNudgeState::Obsolete,
        Stored::Failed => LaneNudgeState::Failed,
    }
}

fn source_of(value: StoredSource) -> LaneAttentionSource {
    match value {
        StoredSource::Lane => LaneAttentionSource::Lane,
        StoredSource::Questions => LaneAttentionSource::Questions,
        StoredSource::Report => LaneAttentionSource::Report,
        StoredSource::Capacity => LaneAttentionSource::Capacity,
        StoredSource::WakeGuard => LaneAttentionSource::WakeGuard,
        StoredSource::Delivery => LaneAttentionSource::Delivery,
        StoredSource::Stall => LaneAttentionSource::Stall,
    }
}

/// Prefix of a [`LeadAttentionPage`] cursor.
const CURSOR_PREFIX: &str = "la1.";
/// Leading bytes of the lead's digest a cursor carries to bind itself to one lead.
const CURSOR_LEAD_TAG_BYTES: usize = 8;

fn lead_tag(lead: &ThreadId) -> [u8; CURSOR_LEAD_TAG_BYTES] {
    let digest = Sha256::digest(lead.as_str().as_bytes());
    let mut tag = [0; CURSOR_LEAD_TAG_BYTES];
    tag.copy_from_slice(&digest[..CURSOR_LEAD_TAG_BYTES]);
    tag
}

/// The cursor that resumes after the lane `raw_lane_id` of `lead`'s walk.
fn encode_cursor(
    lead: &ThreadId,
    raw_lane_id: &str,
) -> Result<LaneAttentionCursor, WorkbenchError> {
    let mut bytes = lead_tag(lead).to_vec();
    bytes.extend_from_slice(raw_lane_id.as_bytes());
    LaneAttentionCursor::new(format!("{CURSOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))).map_err(
        |_| {
            error(
                ErrorCode::Internal,
                "the lane attention cursor cannot be built",
            )
        },
    )
}

/// The raw lane id a cursor of `lead` resumes after.
fn decode_cursor(lead: &ThreadId, cursor: &LaneAttentionCursor) -> Result<String, WorkbenchError> {
    let wrong = || error(ErrorCode::Conflict, "unknown page cursor or wrong query");
    let bytes = cursor
        .as_str()
        .strip_prefix(CURSOR_PREFIX)
        .and_then(|rest| URL_SAFE_NO_PAD.decode(rest).ok())
        .ok_or_else(wrong)?;
    let (tag, lane) = bytes
        .split_at_checked(CURSOR_LEAD_TAG_BYTES)
        .ok_or_else(wrong)?;
    if tag != lead_tag(lead) || lane.is_empty() {
        return Err(wrong());
    }
    String::from_utf8(lane.to_vec()).map_err(|_| wrong())
}

/// One page of the attention of the lanes `q.lead_thread` manages (one read snapshot).
fn lead_attention(
    runtime: &AgentRuntime,
    q: &ListLeadAttention,
) -> Result<LeadAttentionPage, WorkbenchError> {
    let after = q
        .after
        .as_ref()
        .map(|cursor| decode_cursor(&q.lead_thread, cursor))
        .transpose()?;
    // The converter is CPU only and runs inside the reader: it decides what counts against
    // the page's budget.
    let read = runtime
        .with_storage_reader(|db| {
            db.lead_attention_groups(q.lead_thread.as_str(), after.as_deref(), &attention_item)
        })
        .map_err(storage_error)?
        .ok_or_else(|| error(ErrorCode::StorageUnavailable, "storage is unavailable"))?;
    let mut unlisted = read.unlisted;
    let mut groups = Vec::with_capacity(read.groups.len());
    for group in read.groups {
        match wire_group(group) {
            Some(group) => groups.push(group),
            None => unlisted = unlisted.saturating_add(1),
        }
    }
    // A run of damaged lanes longer than a page counts more lanes than the wire carries: the
    // count is cut to what the page can hold.
    let room = MAX_LEAD_ATTENTION_LANES.saturating_sub(groups.len());
    unlisted = unlisted.min(u32::try_from(room).unwrap_or(u32::MAX));
    let next_after = read
        .next_after
        .as_deref()
        .map(|raw| encode_cursor(&q.lead_thread, raw))
        .transpose()?;
    let page = LeadAttentionPage {
        groups,
        unlisted,
        next_after,
    };
    if let Err(invalid) = page.validate() {
        tracing::error!(%invalid, "a lead attention page failed its own validation");
        return Err(error(
            ErrorCode::Internal,
            "the lead attention page is invalid",
        ));
    }
    Ok(page)
}

/// A stored group as the wire carries it; `None` for a lane whose id the wire cannot carry.
fn wire_group(group: StoredGroup<LaneAttentionItem>) -> Option<LaneAttentionGroup> {
    let Ok(lane) = LaneId::new(&group.lane_id) else {
        tracing::warn!("a lane id the wire cannot carry is left out of the lead attention page");
        return None;
    };
    Some(LaneAttentionGroup {
        lane,
        management_revision: group.management_revision.map(Revision),
        items: group.items,
        more: group.more,
        unreadable: group.unreadable.into_iter().map(source_of).collect(),
    })
}

/// The lane's current close for `GetLane`. A close whose payload cannot be decoded is the
/// `report` source's unreadable value; a domain state (tombstoned lead, a refusal) means no
/// close, as it always did; a database failure is an error.
fn close_read(
    db: &storage::Database,
    lane: &LaneRecord,
    unreadable: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Option<LaneCurrentClose>, storage::StorageError> {
    use storage::StorageError;
    if !lane.policy.is_managed() {
        return Ok(None);
    }
    match db.current_lane_close(&lane.lane_id) {
        Ok(close) => Ok(close.as_ref().and_then(close_mark)),
        Err(e) if e.is_data_decode_error() => {
            tracing::warn!(lane_id = %lane.lane_id, "lane close cannot be decoded; shown as absent");
            unreadable.insert(LaneAttentionSource::Report);
            Ok(None)
        }
        Err(
            StorageError::Tombstoned { .. }
            | StorageError::LaneOperation(_)
            | StorageError::LaneNotFound { .. },
        ) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the lead's delivery destination is stopped: `None` when its record cannot be
/// decoded (named as `delivery`), `Some(false)` for a lane no lead manages.
fn lead_destination_stopped(
    db: &storage::Database,
    lane: &LaneRecord,
    unreadable: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Option<bool>, storage::StorageError> {
    let Some(lead) = &lane.lead_thread_id else {
        return Ok(Some(false));
    };
    match db.lane_delivery_destination(lead) {
        Ok(destination) => Ok(Some(destination.is_some_and(|d| d.stopped))),
        Err(e) if e.is_data_decode_error() => {
            tracing::warn!(lane_id = %lane.lane_id, "lead delivery destination cannot be decoded");
            unreadable.insert(LaneAttentionSource::Delivery);
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

type DetailRead = (
    LaneRecord,
    Option<event_bus::lane::LaneReport>,
    bool,
    Option<StoredGroup<LaneAttentionItem>>,
    Option<LaneCurrentClose>,
    Option<bool>,
    BTreeSet<LaneAttentionSource>,
    Option<ReportRefs>,
);

fn lane_detail(
    runtime: &AgentRuntime,
    lane_id: &LaneId,
    request: &mut RefRead<'_>,
) -> Result<(LaneDetail, Option<ReportRefs>), WorkbenchError> {
    let read = runtime
        .with_storage_reader(|db| {
            // One snapshot: the lane, its report, what the report refers to, its attention and
            // its close are one commit.
            db.read_snapshot(|db| -> Result<Option<DetailRead>, storage::StorageError> {
                let Some(lane) = db.lane(lane_id.as_str())? else {
                    return Ok(None);
                };
                let (report, report_unreadable) = latest_report(db, &lane)?;
                let refs = report
                    .as_ref()
                    .map(|report| request.report(db, &lane.thread_id, &report.artifact_refs))
                    .transpose()?;
                let group = db.lane_attention_group(lane_id.as_str(), &attention_item)?;
                let mut unreadable = BTreeSet::new();
                let close = close_read(db, &lane, &mut unreadable)?;
                let lead_stopped = lead_destination_stopped(db, &lane, &mut unreadable)?;
                Ok(Some((
                    lane,
                    report,
                    report_unreadable,
                    group,
                    close,
                    lead_stopped,
                    unreadable,
                    refs,
                )))
            })
        })
        .map_err(storage_error)?
        .ok_or_else(|| error(ErrorCode::StorageUnavailable, "storage is unavailable"))?;
    let Some((
        lane,
        report,
        unreadable,
        group,
        close,
        lead_stopped,
        mut attention_unreadable,
        refs,
    )) = read
    else {
        return Err(error(ErrorCode::NotFound, "unknown lane"));
    };
    let summary = summary_of(&lane, report.as_ref(), unreadable, close)
        .ok_or_else(|| error(ErrorCode::Internal, "the lane has an invalid identity"))?;
    debug_assert!(group.as_ref().is_none_or(|group| {
        group.management_revision == Some(lane.management_revision)
            || group.unreadable.contains(&StoredSource::Lane)
    }));
    let (readiness_of, held_notices, items) = match group {
        Some(group) => {
            attention_unreadable.extend(group.unreadable.iter().copied().map(source_of));
            (group.readiness, group.stop_pending, group.items)
        }
        None => (None, None, Vec::new()),
    };
    let latest = report.as_ref().map(|report| LaneReportView {
        seq: Sequence(report.report_seq),
        status: report_status(report.status),
        summary: text(&report.summary, 1024),
        needs_human: report.needs_human,
        // Filled once the artifact files were checked.
        artifact_refs: Vec::new(),
        unreadable_refs: 0,
        management_revision: Revision(report.management_revision),
        brief_revision: Revision(report.brief_revision),
        created_at: millis(report.created_at_ns),
    });
    let ready = report
        .as_ref()
        .filter(|report| report.status == LaneStatus::Ready)
        .map(|report| LaneReadyView {
            report_seq: Sequence(report.report_seq),
            brief_revision: Revision(report.brief_revision),
            brief_changed_since: lane.brief_revision > report.brief_revision,
            readiness: readiness_of
                .map(readiness)
                .unwrap_or(LaneReadyState::NoEvidence),
        });
    let detail = LaneDetail {
        detached_since_management_revision: lane.detached_since_management_revision.map(Revision),
        latest_report: latest,
        ready,
        delivery: LaneDeliveryView {
            held: lead_stopped == Some(true) || held_notices.is_some(),
            pending_count: held_notices.map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX)),
        },
        attention: items
            .iter()
            .map(|item| LaneAttentionBrief {
                tag: brief_tag(&item.kind),
                summary: text(&item.summary, 1024),
                revision: item.revision,
                since: item.since,
                available_actions: item.available_actions.clone(),
            })
            .collect(),
        attention_unreadable: attention_unreadable.into_iter().collect(),
        summary,
    };
    Ok((detail, refs))
}

/// Whether a run of the lane's thread is working now. A run idle between turns (waiting for
/// its next input) or finished is not; a lane that idles must not read as busy. A close does
/// not stop a working run either.
fn thread_has_working_run(
    runtime: &AgentRuntime,
    db: &storage::Database,
    thread_id: &str,
) -> Result<bool, storage::StorageError> {
    for agent in runtime.list_agents() {
        if !matches!(agent.phase, AgentRunPhase::Pending | AgentRunPhase::Running) {
            continue;
        }
        let thread = match db.thread_of_run(&agent.run_id.to_string())? {
            Some(row) => Some(row.thread_id),
            None => storage::threads::parse_chat_run_name(&agent.name)
                .map(|(_, thread)| thread.to_owned()),
        };
        if thread.as_deref() == Some(thread_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn artifact_revision_view(
    revision: &event_bus::lane::ArtifactRevision,
) -> LaneArtifactRevisionView {
    use event_bus::lane::ArtifactRevision;
    let (kind, value) = match revision {
        ArtifactRevision::CommitSha(value) => (LaneArtifactRevisionKind::CommitSha, value),
        ArtifactRevision::Sha256(value) => (LaneArtifactRevisionKind::Sha256, value),
    };
    LaneArtifactRevisionView {
        kind,
        value: text(value, MAX_CLOSE_PREVIEW_ITEM_BYTES),
    }
}

/// What a person reads before ending `lane_id`, from one snapshot of the ledger. The storage
/// preview is the source; this only bounds it for the wire and adds whether a run is live.
fn close_preview(
    runtime: &AgentRuntime,
    lane_id: &LaneId,
) -> Result<LaneClosePreview, WorkbenchError> {
    let read = runtime
        .with_storage_reader(|db| {
            if db.lane(lane_id.as_str())?.is_none() {
                return Ok(Err(error(ErrorCode::NotFound, "unknown lane")));
            }
            let preview = match db.lane_close_preview(lane_id.as_str()) {
                Ok(preview) => preview,
                Err(storage::StorageError::LaneOperation(LaneOperationError::NotAttached)) => {
                    return Ok(Err(refusal("not_attached")));
                }
                Err(other) => return Err(other),
            };
            let running = thread_has_working_run(runtime, db, &preview.lane.thread_id)?;
            Ok(Ok((preview, running)))
        })
        .map_err(storage_error)?
        .ok_or_else(|| error(ErrorCode::StorageUnavailable, "storage is unavailable"))?;
    let (preview, running) = read?;
    let lane = &preview.lane;
    let invalid = || error(ErrorCode::Internal, "the lane has an invalid identity");
    Ok(LaneClosePreview {
        lane_id: LaneId::new(&lane.lane_id).map_err(|_| invalid())?,
        thread_id: ThreadId::new(&lane.thread_id).map_err(|_| invalid())?,
        objective: text(&lane.brief.objective, MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES),
        acceptance_criteria: lane
            .brief
            .acceptance_criteria
            .iter()
            .take(MAX_CLOSE_PREVIEW_CRITERIA)
            .map(|criterion| text(criterion, MAX_CLOSE_PREVIEW_ITEM_BYTES))
            .collect(),
        brief_revision: Revision(preview.context.brief_revision),
        management_revision: Revision(preview.context.management_revision),
        request_revision: Revision(preview.context.request_revision),
        ready: preview.ready.as_ref().map(|ready| LaneClosePreviewReady {
            report_seq: Sequence(ready.report_seq),
            brief_revision: Revision(ready.brief_revision),
            summary: text(&ready.summary, 1024),
            artifact_revision: ready.artifact_revision.as_ref().map(artifact_revision_view),
            artifact_refs: ready
                .artifact_refs
                .iter()
                .take(MAX_CLOSE_PREVIEW_ARTIFACT_REFS)
                .map(|reference| text(&reference.display_text(), MAX_CLOSE_PREVIEW_ITEM_BYTES))
                .collect(),
            artifact_ref_count: u32::try_from(ready.artifact_refs.len()).unwrap_or(u32::MAX),
        }),
        open_question_count: u32::try_from(preview.open_question_count).unwrap_or(u32::MAX),
        running,
        current_close: preview.current_close.as_ref().and_then(close_mark),
    })
}

/// A report reference as the lane reported it, cut to what one view carries. A path, url or text
/// is only ever shown; `refs` resolves artifacts and pull requests.
pub(crate) fn report_ref_view(
    reference: &event_bus::lane::LaneReportArtifactRef,
) -> LaneReportRefView {
    use event_bus::lane::{LaneArtifactRef, LaneReportArtifactRef};
    let shown = |value: &str| text(value, MAX_LANE_REPORT_REF_BYTES);
    match reference {
        LaneReportArtifactRef::Text(value) => LaneReportRefView::Text { text: shown(value) },
        LaneReportArtifactRef::Typed(LaneArtifactRef::Artifact { id }) => {
            LaneReportRefView::Artifact { id: shown(id) }
        }
        LaneReportArtifactRef::Typed(LaneArtifactRef::PullRequest { repo, number }) => {
            LaneReportRefView::PullRequest {
                repo: shown(repo),
                number: *number,
            }
        }
        LaneReportArtifactRef::Typed(LaneArtifactRef::Path { path }) => {
            LaneReportRefView::Path { path: shown(path) }
        }
        LaneReportArtifactRef::Typed(LaneArtifactRef::Url { url }) => {
            LaneReportRefView::Url { url: shown(url) }
        }
    }
}

fn refusal(code: &str) -> WorkbenchError {
    let kind = match code {
        "stale_management_revision" | "not_the_threads_root" => ErrorCode::StaleRevision,
        "not_current_lead" => ErrorCode::PermissionDenied,
        "lane_unavailable" | "thread_deleted" => ErrorCode::NotFound,
        "storage_unavailable" => ErrorCode::StorageUnavailable,
        _ => ErrorCode::Conflict,
    };
    WorkbenchError::new(
        kind,
        code,
        if kind == ErrorCode::StaleRevision {
            RetryAdvice::AfterResync
        } else {
            RetryAdvice::Never
        },
    )
}

/// Deliver the notices held for `request.lead_thread_id` again, if the request
/// still names the lane's current management revision, its current lead and the
/// lead's current root run. A request made against an older one changes
/// nothing. The caller has checked that the actor is a human.
///
/// # Errors
/// `StaleRevision` for a management revision or a root run that is no longer
/// current, `PermissionDenied` for a lead that is not the lane's, `Conflict`
/// when the runtime refuses (for example the lead was stopped and must be
/// continued first), `NotFound` for an unknown lane or a deleted lead thread.
pub fn resume_deliveries(
    runtime: &AgentRuntime,
    request: &ResumeLaneDeliveries,
) -> Result<LaneDeliveriesResumed, WorkbenchError> {
    let lane = runtime
        .with_storage_reader(|db| db.lane(request.lane_id.as_str()))
        .map_err(|_| refusal("storage_unavailable"))?
        .flatten()
        .ok_or_else(|| refusal("lane_unavailable"))?;
    if Revision(lane.management_revision) != request.expected_management_revision {
        return Err(refusal("stale_management_revision"));
    }
    if lane.lead_thread_id.as_deref() != Some(request.lead_thread_id.as_str()) {
        return Err(refusal("not_current_lead"));
    }
    let run = request
        .expected_lead_root_run_id
        .as_str()
        .parse::<runtime::RunId>()
        .map_err(|_| refusal("not_the_threads_root"))?;
    runtime
        .resume_lane_deliveries(request.lead_thread_id.as_str(), run)
        .map_err(|error| {
            if matches!(
                error,
                runtime::RuntimeError::RunRestoreFailed {
                    reason: runtime::RunRestoreFailure::ThreadDeleted(_),
                    ..
                }
            ) {
                return refusal("thread_deleted");
            }
            let reason = error.to_string();
            if reason.contains("not_the_threads_root") {
                refusal("not_the_threads_root")
            } else if reason.contains("lead_stopped") {
                refusal("lead_stopped")
            } else {
                refusal("resume_refused")
            }
        })?;
    Ok(LaneDeliveriesResumed {
        lane_id: request.lane_id.clone(),
        lead_thread_id: request.lead_thread_id.clone(),
        root_run_id: request.expected_lead_root_run_id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(current_lead: Option<&str>) -> LaneSummary {
        serde_json::from_value(serde_json::json!({
            "lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": current_lead,
            "policy": "attached", "management_revision": "1", "brief_revision": "1",
            "objective_preview": "o", "generation": "1", "start": "started",
            "last_activity_at": "1", "revision": "1"
        }))
        .unwrap()
    }

    fn thread(id: &str) -> ThreadId {
        ThreadId::new(id).unwrap()
    }

    /// Lead A hands the lane to B, which detaches it, and C takes it, all before the first
    /// event is read: each event is read against the ledger as it is by then (led by C).
    #[test]
    fn a_lead_left_by_the_lane_hears_of_the_change_even_when_the_ledger_ran_ahead() {
        let mut leads = AnnouncedLeads::new();
        let told = |leads: &mut AnnouncedLeads, at_event: Option<&str>| {
            let mut also_for = Vec::new();
            tell_leads(
                leads,
                &lane(Some("lead-c")),
                at_event.map(thread),
                &mut also_for,
            );
            also_for
        };
        assert_eq!(told(&mut leads, Some("lead-b")), [thread("lead-b")]);
        // The detach: B was the lead before it, and is named though the ledger says C.
        assert_eq!(told(&mut leads, None), [thread("lead-b")]);
        // C takes it after the detach: the detach already told B, and nothing is left over.
        assert!(told(&mut leads, Some("lead-c")).is_empty());
    }

    #[test]
    fn a_lead_known_from_the_ledger_at_start_hears_of_the_first_change_after_a_restart() {
        let mut leads = AnnouncedLeads::from([("l1".to_owned(), thread("lead-a"))]);
        let mut also_for = Vec::new();
        tell_leads(
            &mut leads,
            &lane(Some("lead-b")),
            Some(thread("lead-b")),
            &mut also_for,
        );
        assert_eq!(also_for, [thread("lead-a")]);
    }

    /// An id of `len` bytes of the characters the wire allows and a text format must escape.
    fn awkward(len: usize, tail: &str) -> String {
        format!("{}{tail}", "\"".repeat(len - tail.len()))
    }

    /// The lane id of group `index`: 122 quotes, then six characters that spell `index` in
    /// binary (`"` is 0, `\` is 1), so that byte order is the order of `index`.
    fn lane_id(index: usize) -> String {
        let bits: String = (0..6)
            .rev()
            .map(|bit| if (index >> bit) & 1 == 1 { '\\' } else { '"' })
            .collect();
        format!("{}{bits}", "\"".repeat(122))
    }

    fn restore_failed(lane: &str, failure_ref: &str) -> StoredItem {
        let control = "\u{1}".repeat(300);
        StoredItem {
            id: "f".repeat(64),
            lane_id: lane.to_owned(),
            lead_thread_id: awkward(128, "\\\\"),
            management_revision: u64::MAX,
            revision: u64::MAX,
            kind: StoredKind::RestoreFailed {
                destination_thread_id: awkward(128, "\\"),
                failure_ref: failure_ref.to_owned(),
                attempts: u32::MAX,
                suppressed: true,
            },
            since_at_ns: i64::MAX,
            summary: control.clone(),
            evidence_refs: vec![control; 8],
            available_actions: vec![StoredAction::Inspect, StoredAction::Resume],
        }
    }

    fn stored_group(index: usize, items: usize, more: bool) -> StoredGroup<LaneAttentionItem> {
        let lane = lane_id(index);
        StoredGroup {
            lane_id: lane.clone(),
            management_revision: Some(u64::MAX),
            items: (0..items)
                .map(|_| {
                    attention_item(&restore_failed(&lane, &awkward(512, "ab"))).expect("converts")
                })
                .collect(),
            more,
            unreadable: BTreeSet::new(),
            readiness: None,
            stop_pending: None,
        }
    }

    // Given: the largest page the producer can build: 64 lanes with 128-byte ids of quotes and
    //   backslashes, 31 items in all, every item a RestoreFailed whose destination, lead, summary
    //   and references are the longest and costliest to escape, and a failure reference of
    //   exactly 512 bytes of which 510 are quotes
    // When: it is converted by the host and validated
    // Then: it validates within the wire bound and every failure reference is kept whole
    #[test]
    fn the_producer_worst_lead_attention_page_fits_the_wire_bound() {
        let mut stored = vec![stored_group(0, 15, false)];
        stored.extend((1..63).map(|index| stored_group(index, 0, false)));
        stored.push(stored_group(63, MAX_LANE_ATTENTION_GROUP_ITEMS, true));
        let groups: Vec<_> = stored
            .into_iter()
            .map(|group| wire_group(group).unwrap())
            .collect();
        let page = LeadAttentionPage {
            groups,
            unlisted: 0,
            next_after: None,
        };
        assert_eq!(page.groups.len(), MAX_LEAD_ATTENTION_LANES);
        page.validate().unwrap();
        let bytes = serde_json::to_vec(&page).unwrap().len();
        eprintln!("producer-worst lead attention page: {bytes} bytes");
        assert!(bytes <= workbench_protocol::lane_attention::LEAD_ATTENTION_PAGE_WIRE_MAX_BYTES);
        for item in page.groups.iter().flat_map(|group| &group.items) {
            let LaneAttentionKind::RestoreFailed { failure_ref, .. } = &item.kind else {
                panic!("RestoreFailed expected");
            };
            assert_eq!(failure_ref, &awkward(512, "ab"));
            assert_eq!(serde_json::to_string(failure_ref).unwrap().len(), 1024);
        }
    }

    // Given: a failure reference of 512 quotes, which the wire would have to cut
    // When: the item is converted
    // Then: the item is refused instead of carrying a different reference
    #[test]
    fn a_failure_reference_that_would_be_cut_makes_the_item_unconvertible() {
        let lane = lane_id(0);
        assert!(attention_item(&restore_failed(&lane, &awkward(512, "ab"))).is_some());
        assert!(attention_item(&restore_failed(&lane, &"\"".repeat(512))).is_none());
    }
}
