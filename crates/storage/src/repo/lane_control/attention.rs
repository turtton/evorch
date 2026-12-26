//! Derived unresolved state, not a second notifications ledger. Snapshot cursors
//! fail closed on any projection change and survive a restart unchanged.
use super::*;
use std::collections::BTreeSet;
#[derive(Serialize, serde::Deserialize)]
struct Cursor {
    filter: String,
    snapshot: String,
    position: usize,
}
fn preview(s: &str) -> String {
    let mut n = s.len().min(256);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].into()
}
fn item(
    l: &LaneRecord,
    key: &impl Serialize,
    revision: u64,
    since: i64,
    kind: LaneAttentionKind,
    summary: &str,
    actions: Vec<LaneAttentionAction>,
) -> Result<LaneAttentionItem, StorageError> {
    Ok(LaneAttentionItem {
        id: digest(&(&l.lane_id, l.management_revision, key))?,
        lane_id: l.lane_id.clone(),
        lead_thread_id: l.lead_thread_id.clone().unwrap_or_default(),
        management_revision: l.management_revision,
        revision,
        kind,
        since_at_ns: since,
        summary: preview(summary),
        evidence_refs: vec![],
        available_actions: actions,
    })
}
/// The newest verification of the lane whose Reviewer run still exists.
pub(crate) const LATEST_VERIFICATION: &str = "SELECT payload FROM lane_verifications WHERE lane_id=?1 AND reviewer_run_id NOT IN (SELECT run_id FROM run_tombstones) ORDER BY rowid DESC LIMIT 1";
/// What the ledger knows of the review of a Ready report. Informative only: no state here
/// stops the lead (or a person) from closing. Derives only; reading changes nothing. A
/// database failure is an error, never "no evidence".
pub(crate) fn ready_readiness(
    conn: &Connection,
    l: &LaneRecord,
    report: &LaneReport,
) -> Result<LaneReadyState, StorageError> {
    let state: Option<String> = conn
        .query_row(LATEST_VERIFICATION, [&l.lane_id], |r| r.get(0))
        .optional()?;
    let verification = state
        .as_deref()
        .map(parse::<LaneVerification>)
        .transpose()?;
    let current = match verification {
        Some(v) if target_of(conn, l, report)?.as_ref() == Some(&v.target) => Some(v),
        _ => None,
    };
    Ok(match current {
        Some(v) => match (derived_state(conn, &v)?, v.submission.as_ref()) {
            (LaneVerificationState::Pending | LaneVerificationState::Submitted, _) => {
                LaneReadyState::ReviewInProgress
            }
            (LaneVerificationState::Incomplete, _) => LaneReadyState::ReviewIncomplete,
            (LaneVerificationState::Completed, Some(s))
                if s.verdict == LaneVerificationVerdict::Approved
                    && s.checks.iter().all(|c| c.passed) =>
            {
                LaneReadyState::AwaitingClose
            }
            _ => LaneReadyState::ReviewRejected,
        },
        None if report.artifact_revision.is_none() => LaneReadyState::NoEvidence,
        None => LaneReadyState::Unreviewed,
    })
}
fn items(
    conn: &Connection,
    f: &LaneAttentionFilter,
) -> Result<Vec<LaneAttentionItem>, StorageError> {
    let mut rows=conn.prepare("SELECT l.lane_id FROM lanes l JOIN threads t ON t.thread_id=l.thread_id WHERE l.lead_thread_id=?1 AND l.policy<>'detached' AND (?2 IS NULL OR t.project_id=?2) AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND l.lead_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) ORDER BY l.lane_id")?;
    let ids = rows
        .query_map(params![f.lead_thread_id, f.project_id], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = Vec::new();
    for lane_id in ids {
        lane_items(conn, &lane_id, i64::MAX, &mut result)?;
    }
    result.sort_by(|a, b| b.since_at_ns.cmp(&a.since_at_ns).then(a.id.cmp(&b.id)));
    Ok(result)
}
macro_rules! pending_questions {
    () => {
        "FROM lane_question_routes r JOIN user_questions q ON q.id=r.question_id WHERE r.lane_id=?1 AND r.management_revision=?2 AND q.answered=0 AND q.cancelled=0 AND (CASE WHEN json_valid(q.payload) THEN json_extract(q.payload,'$.group_id') END) IS NOT NULL AND r.requester_run_id NOT IN (SELECT run_id FROM run_tombstones) AND r.requester_root_run_id NOT IN (SELECT run_id FROM run_tombstones) AND r.requester_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)"
    };
}
/// The pending questions routed to a lane for its current management.
pub(crate) const PENDING_QUESTIONS: &str = pending_questions!();
/// The rows of [`PENDING_QUESTIONS`]: the route and the question payload, in question order.
pub(crate) const PENDING_QUESTION_ROWS: &str = concat!(
    "SELECT r.payload,q.payload ",
    pending_questions!(),
    " ORDER BY r.question_id"
);
/// A lane's pending and recovery destinations: its thread, its lead and the destinations of
/// its pending notices, each with the notices it holds for the lane's current management.
pub(crate) const DESTINATIONS_SQL: &str = "SELECT d.thread_id,(SELECT COUNT(*) FROM lane_notifications n WHERE n.lane_id=?1 AND n.management_revision=?2 AND n.destination_thread_id=d.thread_id AND n.state='pending'),d.stopped,d.last_nack FROM lane_delivery_destinations d WHERE d.thread_id IN (SELECT destination_thread_id FROM lane_notifications WHERE lane_id=?1 AND management_revision=?2 AND state='pending' UNION SELECT destination_thread_id FROM lane_recovery_episodes WHERE state<>'resolved' AND attempts>0 AND destination_thread_id IN (?3,?4)) AND d.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) ORDER BY d.thread_id";
/// The stall episodes of the lane's current management and progress epoch. A row that is
/// already resolved is dropped after it is decoded: evaluating the payload here would turn
/// one malformed row into an SQL error for every lane.
pub(crate) const STALL_ROWS: &str = "SELECT payload FROM lane_stall_episodes WHERE lane_id=?1 AND management_revision=?2 AND progress_epoch=(SELECT progress_epoch FROM lanes WHERE lane_id=?1) ORDER BY episode_id";
/// One page of a lead's lane ids, in id order, that the attention read model lists.
pub(crate) const ELIGIBLE_PAGE: &str = "SELECT l.lane_id FROM lanes l JOIN threads t ON t.thread_id=l.thread_id WHERE l.lead_thread_id=?1 AND l.policy<>'detached' AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND l.lead_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND l.lane_id > ?2 ORDER BY l.lane_id LIMIT ?3";
/// Whether one lane is listed by the attention read model.
pub(crate) const LANE_ELIGIBLE: &str = "SELECT 1 FROM lanes l JOIN threads t ON t.thread_id=l.thread_id WHERE l.lane_id=?1 AND l.lead_thread_id IS NOT NULL AND l.policy<>'detached' AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND l.lead_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)";
const MANAGEMENT_REVISION_SQL: &str = "SELECT management_revision FROM lanes WHERE lane_id=?1";

/// How many pending questions [`lane_items`] would list for the lane, counted without
/// reading any of them.
pub(crate) fn pending_question_count(
    conn: &Connection,
    lane_id: &str,
    management_revision: u64,
) -> Result<u64, StorageError> {
    Ok(conn.query_row(
        &format!("SELECT COUNT(*) {PENDING_QUESTIONS}"),
        params![lane_id, management_revision],
        |r| r.get(0),
    )?)
}

/// How many pending questions [`lane_candidates`] reads.
pub(crate) enum QuestionRead {
    /// At most this many rows, as the strict reads bound them.
    Limit(i64),
    /// Rows are read until this many items were admitted: a row that cannot be read or
    /// converted does not use the budget.
    Admitted(usize),
}

/// A stored item with the caller's form of it.
type Candidate<T> = (LaneAttentionItem, T);

/// Logs an unreadable source. A lane id that may not be named (the lane may be damaged, and
/// its id is untrusted text) is left out of the line.
fn unreadable_source(lane_id: &str, source: LaneAttentionSource) {
    if crate::lanes::lane_id_is_nameable(lane_id) {
        tracing::warn!(%lane_id, ?source, "attention source unreadable");
    } else {
        tracing::warn!(
            ?source,
            "attention source unreadable; the lane id is withheld"
        );
    }
}

/// Isolates one source of a lane: with `isolate`, a stored value that cannot be decoded names
/// `source` in `flags` and yields `None`; every other error, and every error without
/// `isolate`, is returned.
fn isolated<R>(
    isolate: bool,
    lane_id: &str,
    source: LaneAttentionSource,
    flags: &mut BTreeSet<LaneAttentionSource>,
    body: impl FnOnce(&mut BTreeSet<LaneAttentionSource>) -> Result<R, StorageError>,
) -> Result<Option<R>, StorageError> {
    match body(flags) {
        Ok(value) => Ok(Some(value)),
        Err(e) if isolate && e.is_data_decode_error() => {
            unreadable_source(lane_id, source);
            flags.insert(source);
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Isolates one row of a source: with `isolate`, a decode error flags `source` and the row is
/// skipped; any other error is returned.
fn skip_row(
    isolate: bool,
    lane_id: &str,
    source: LaneAttentionSource,
    flags: &mut BTreeSet<LaneAttentionSource>,
    e: StorageError,
) -> Result<(), StorageError> {
    if isolate && e.is_data_decode_error() {
        unreadable_source(lane_id, source);
        flags.insert(source);
        Ok(())
    } else {
        Err(e)
    }
}

/// Converts a decoded item; one the caller cannot convert flags `source` and is dropped.
fn admit<T>(
    source: LaneAttentionSource,
    flags: &mut BTreeSet<LaneAttentionSource>,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    item: LaneAttentionItem,
) -> Option<Candidate<T>> {
    match convert(&item) {
        Some(value) => Some((item, value)),
        None => {
            flags.insert(source);
            None
        }
    }
}

/// The attention items of one lane, unsorted: the strict form, which fails on any error
/// (an unreadable latest report is ignored). `question_limit` bounds how many pending
/// questions are read (`i64::MAX` for all), so a caller that shows a few reads few.
pub(crate) fn lane_items(
    conn: &Connection,
    lane_id: &str,
    question_limit: i64,
    result: &mut Vec<LaneAttentionItem>,
) -> Result<(), StorageError> {
    let l = lane(conn, lane_id)?;
    let mut found = Vec::new();
    lane_candidates(
        conn,
        &l,
        QuestionRead::Limit(question_limit),
        false,
        &|_| Some(()),
        &mut found,
        &mut BTreeSet::new(),
    )?;
    result.extend(found.into_iter().map(|(item, ())| item));
    Ok(())
}

/// The attention items of one lane with the caller's form of each, unsorted, one source at a
/// time. With `isolate`, a source (or a row of it) that cannot be decoded, or whose item
/// `convert` rejects, is named in `unreadable` and the other sources and rows are still read.
pub(crate) fn lane_candidates<T>(
    conn: &Connection,
    l: &LaneRecord,
    questions: QuestionRead,
    isolate: bool,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    out: &mut Vec<Candidate<T>>,
    unreadable: &mut BTreeSet<LaneAttentionSource>,
) -> Result<(), StorageError> {
    use LaneAttentionSource as Source;
    let id = l.lane_id.as_str();
    let found = isolated(isolate, id, Source::Questions, unreadable, |flags| {
        question_items(conn, l, &questions, isolate, convert, flags)
    })?;
    out.extend(found.into_iter().flatten());
    let found = isolated(isolate, id, Source::Report, unreadable, |flags| {
        report_items(conn, l, isolate, convert, flags)
    })?;
    out.extend(found.into_iter().flatten());
    let found = isolated(isolate, id, Source::Capacity, unreadable, |flags| {
        capacity_items(conn, l, convert, flags)
    })?;
    out.extend(found.into_iter().flatten());
    let found = isolated(isolate, id, Source::WakeGuard, unreadable, |flags| {
        guard_items(conn, l, convert, flags)
    })?;
    out.extend(found.into_iter().flatten());
    let found = isolated(isolate, id, Source::Delivery, unreadable, |flags| {
        delivery_items(conn, l, isolate, convert, flags)
    })?;
    out.extend(found.into_iter().flatten());
    let found = isolated(isolate, id, Source::Stall, unreadable, |flags| {
        stall_items(conn, l, isolate, convert, flags)
    })?;
    out.extend(found.into_iter().flatten());
    Ok(())
}

fn question_item(
    l: &LaneRecord,
    row: &rusqlite::Row<'_>,
) -> Result<LaneAttentionItem, StorageError> {
    let route: QuestionRouting = parse(&row.get::<_, String>(0)?)?;
    let q: event_bus::UserQuestion = parse(&row.get::<_, String>(1)?)?;
    let route_responder = route.responder.clone();
    let actions = if matches!(&route.responder,QuestionResponder::Lead{thread_id} if Some(thread_id)==l.lead_thread_id.as_ref())
    {
        vec![
            LaneAttentionAction::Answer,
            LaneAttentionAction::RouteToUser,
        ]
    } else {
        vec![LaneAttentionAction::Inspect]
    };
    item(
        l,
        &("question", &q.id),
        route.routing_revision,
        l.created_at_ns,
        LaneAttentionKind::QuestionPending {
            question_id: q.id.clone(),
            responder: route.responder,
            routing_revision: route.routing_revision,
        },
        if matches!(route_responder, QuestionResponder::Lead { .. }) {
            "A lane question awaits the lead"
        } else {
            &q.heading
        },
        actions,
    )
}

fn question_items<T>(
    conn: &Connection,
    l: &LaneRecord,
    questions: &QuestionRead,
    isolate: bool,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    flags: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Vec<Candidate<T>>, StorageError> {
    let (limit, admit_up_to) = match *questions {
        QuestionRead::Limit(k) => (Some(k), usize::try_from(k).unwrap_or(usize::MAX)),
        QuestionRead::Admitted(n) => (None, n),
    };
    let mut statement = conn.prepare(&match limit {
        Some(_) => format!("{PENDING_QUESTION_ROWS} LIMIT ?3"),
        None => PENDING_QUESTION_ROWS.to_owned(),
    })?;
    let mut rows = match limit {
        Some(k) => statement.query(params![l.lane_id, l.management_revision, k])?,
        None => statement.query(params![l.lane_id, l.management_revision])?,
    };
    let mut found = Vec::new();
    while found.len() < admit_up_to {
        let Some(row) = rows.next()? else { break };
        match question_item(l, row) {
            Ok(entry) => {
                found.extend(admit(LaneAttentionSource::Questions, flags, convert, entry));
            }
            Err(e) => skip_row(
                isolate,
                &l.lane_id,
                LaneAttentionSource::Questions,
                flags,
                e,
            )?,
        }
    }
    Ok(found)
}

fn report_items<T>(
    conn: &Connection,
    l: &LaneRecord,
    isolate: bool,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    flags: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Vec<Candidate<T>>, StorageError> {
    let current = match crate::repo::lanes::current_report_isolated(conn, l)? {
        Ok(report) => report,
        Err(crate::lanes::LatestReportUnreadable) => {
            if isolate {
                flags.insert(LaneAttentionSource::Report);
            }
            None
        }
    };
    let Some(report) = current.filter(|r| {
        r.management_revision == l.management_revision && r.brief_revision == l.brief_revision
    }) else {
        return Ok(Vec::new());
    };
    let mut readiness = None;
    // A lane a person or its lead has closed needs nothing more from anyone.
    let closed: bool = conn.query_row(
        "SELECT current_close_id IS NOT NULL FROM lanes WHERE lane_id=?1",
        [&l.lane_id],
        |r| r.get(0),
    )?;
    let kind = match report.status {
        _ if closed => None,
        LaneStatus::Blocked => Some(LaneAttentionKind::Blocked {
            report_seq: report.report_seq,
        }),
        LaneStatus::Failed => Some(LaneAttentionKind::Failed {
            report_seq: report.report_seq,
            episode_id: report.failure_episode.clone(),
        }),
        LaneStatus::Ready => {
            let state = ready_readiness(conn, l, &report)?;
            readiness = Some(state);
            Some(LaneAttentionKind::ReadyUnclosed {
                ready_seq: report.report_seq,
                readiness: state,
            })
        }
        _ => None,
    };
    let Some(kind) = kind else {
        return Ok(Vec::new());
    };
    let actions = if report.status == LaneStatus::Ready {
        // Close is always the lead's choice; a review is offered unless one
        // is already running or has approved.
        let mut actions = vec![LaneAttentionAction::Close];
        if !matches!(
            readiness,
            Some(LaneReadyState::ReviewInProgress | LaneReadyState::AwaitingClose)
        ) {
            actions.push(LaneAttentionAction::Verify);
        }
        actions.push(LaneAttentionAction::Inspect);
        actions
    } else {
        vec![LaneAttentionAction::Inspect, LaneAttentionAction::Continue]
    };
    let mut entry = item(
        l,
        &("report", report.report_seq),
        report.report_seq,
        report.created_at_ns,
        kind,
        &report.summary,
        actions,
    )?;
    entry.evidence_refs = report
        .artifact_refs
        .into_iter()
        .take(4)
        .map(|s| preview(&s.display_text()))
        .collect();
    Ok(admit(LaneAttentionSource::Report, flags, convert, entry)
        .into_iter()
        .collect())
}

fn capacity_items<T>(
    conn: &Connection,
    l: &LaneRecord,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    flags: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Vec<Candidate<T>>, StorageError> {
    let Some(d) = crate::repo::lane_delivery::capacity_diagnostic(conn, &l.lane_id)? else {
        return Ok(Vec::new());
    };
    let limit = d.capacity.limit();
    let count = match d.capacity {
        crate::lane_delivery::QuestionCapacity::Requester => {
            crate::repo::user_questions::requester_question_count(conn, &d.requester_run_id)?
        }
    };
    if count < u64::from(limit) {
        return Ok(Vec::new());
    }
    let entry = item(
        l,
        &"capacity",
        d.attempts,
        d.first_at_ns,
        LaneAttentionKind::QuestionCapacityBlocked {
            capacity: match d.capacity {
                crate::lane_delivery::QuestionCapacity::Requester => {
                    LaneQuestionCapacity::Requester
                }
            },
            limit,
        },
        "question_capacity_blocked",
        vec![LaneAttentionAction::Inspect],
    )?;
    Ok(admit(LaneAttentionSource::Capacity, flags, convert, entry)
        .into_iter()
        .collect())
}

fn guard_items<T>(
    conn: &Connection,
    l: &LaneRecord,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    flags: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Vec<Candidate<T>>, StorageError> {
    let guard = crate::repo::lane_delivery::guard(conn, &l.lane_id)?;
    if !guard.suppressed {
        return Ok(Vec::new());
    }
    let entry = item(
        l,
        &"wake_guard",
        guard.revision,
        l.updated_at_ns,
        LaneAttentionKind::WakeSuppressed {
            guard_revision: guard.revision,
        },
        "wake_suppressed",
        vec![LaneAttentionAction::Resume],
    )?;
    Ok(admit(LaneAttentionSource::WakeGuard, flags, convert, entry)
        .into_iter()
        .collect())
}

/// A suppressed accepted-input recovery can outlive its last outbox row. Union durable
/// episodes with pending destinations; NACK is only a legacy nudge hint and claiming another
/// batch must not hide the episode. A Stop is derived from the destination row alone, before
/// the recovery episode is read, so a damaged episode cannot hide it.
fn delivery_items<T>(
    conn: &Connection,
    l: &LaneRecord,
    isolate: bool,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    flags: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Vec<Candidate<T>>, StorageError> {
    use LaneAttentionSource::Delivery;
    let mut statement = conn.prepare(DESTINATIONS_SQL)?;
    let mut rows = statement.query(params![
        l.lane_id,
        l.management_revision,
        l.thread_id,
        l.lead_thread_id
    ])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let read = (|| -> Result<_, StorageError> {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })();
        let (destination, count, stopped, nack) = match read {
            Ok(read) => read,
            Err(e) => {
                skip_row(isolate, &l.lane_id, Delivery, flags, e)?;
                continue;
            }
        };
        if stopped {
            let entry = item(
                l,
                &("stop", &destination),
                count,
                l.updated_at_ns,
                LaneAttentionKind::StopPending {
                    destination_thread_id: destination.clone(),
                    pending_count: count,
                },
                "stop_pending",
                vec![LaneAttentionAction::Resume],
            )?;
            found.extend(admit(Delivery, flags, convert, entry));
        }
        let recovery = match crate::repo::lane_delivery::active_recovery(conn, &destination) {
            Ok(recovery) => recovery,
            Err(e) => {
                skip_row(isolate, &l.lane_id, Delivery, flags, e)?;
                continue;
            }
        };
        if recovery.as_ref().is_some_and(|e| e.attempts > 0)
            || nack.as_deref() == Some("\"restore_failed\"")
        {
            let suppressed = recovery
                .as_ref()
                .is_some_and(|e| e.state == crate::lane_delivery::LaneRecoveryState::Suppressed);
            let entry = item(
                l,
                &(
                    "restore",
                    &destination,
                    recovery.as_ref().map(|e| &e.episode_id),
                ),
                recovery.as_ref().map_or(count, |e| e.revision),
                recovery
                    .as_ref()
                    .and_then(|e| e.last_attempt_at_ns)
                    .unwrap_or(l.updated_at_ns),
                LaneAttentionKind::RestoreFailed {
                    destination_thread_id: destination.clone(),
                    failure_ref: recovery.as_ref().map_or_else(
                        || format!("lane_delivery:{destination}"),
                        |e| e.episode_id.clone(),
                    ),
                    attempts: recovery.as_ref().map_or(0, |e| e.attempts),
                    suppressed,
                },
                if suppressed {
                    "restore_retry_suppressed"
                } else {
                    "restore_failed"
                },
                vec![
                    LaneAttentionAction::Inspect,
                    if suppressed {
                        LaneAttentionAction::Resume
                    } else {
                        LaneAttentionAction::Continue
                    },
                ],
            )?;
            found.extend(admit(Delivery, flags, convert, entry));
        }
    }
    Ok(found)
}

fn stall_items<T>(
    conn: &Connection,
    l: &LaneRecord,
    isolate: bool,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
    flags: &mut BTreeSet<LaneAttentionSource>,
) -> Result<Vec<Candidate<T>>, StorageError> {
    use LaneAttentionSource::Stall;
    let mut statement = conn.prepare(STALL_ROWS)?;
    let mut rows = statement.query(params![l.lane_id, l.management_revision])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let episode = row
            .get::<_, String>(0)
            .map_err(StorageError::from)
            .and_then(|payload| parse::<LaneStallEpisode>(&payload));
        let e = match episode {
            Ok(e) => e,
            Err(e) => {
                skip_row(isolate, &l.lane_id, Stall, flags, e)?;
                continue;
            }
        };
        if e.resolved_at_ns.is_some() {
            continue;
        }
        let entry = item(
            l,
            &("stall", &e.episode_id),
            e.revision,
            e.first_detected_at_ns,
            LaneAttentionKind::Stall {
                episode_id: e.episode_id.clone(),
                classification: e.classification,
                nudge_state: e.nudge_state,
            },
            "stall",
            vec![LaneAttentionAction::Inspect, LaneAttentionAction::Continue],
        )?;
        found.extend(admit(Stall, flags, convert, entry));
    }
    Ok(found)
}

/// Reads one lane's group. Everything below runs in the caller's snapshot. `None` for a lane
/// whose record cannot be read and whose id may not be named: it has no group, and the
/// caller counts it.
fn group_of<T>(
    conn: &Connection,
    lane_id: &str,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
) -> Result<Option<LaneAttentionGroup<T>>, StorageError> {
    let l = match crate::repo::lanes::get(conn, lane_id) {
        Ok(Some(l)) => l,
        Ok(None) => {
            return Err(StorageError::LaneNotFound {
                lane_id: lane_id.into(),
            });
        }
        Err(e) if e.is_data_decode_error() => {
            unreadable_source(lane_id, LaneAttentionSource::Lane);
            if !crate::lanes::lane_id_is_nameable(lane_id) {
                return Ok(None);
            }
            let management_revision = match conn
                .query_row(MANAGEMENT_REVISION_SQL, [lane_id], |r| r.get::<_, u64>(0))
                .map_err(StorageError::from)
            {
                Ok(revision) => Some(revision),
                Err(e) if e.is_data_decode_error() => None,
                Err(e) => return Err(e),
            };
            return Ok(Some(LaneAttentionGroup {
                lane_id: lane_id.into(),
                management_revision,
                items: Vec::new(),
                more: false,
                unreadable: BTreeSet::from([LaneAttentionSource::Lane]),
                readiness: None,
                stop_pending: None,
            }));
        }
        Err(e) => return Err(e),
    };
    let mut candidates = Vec::new();
    let mut unreadable = BTreeSet::new();
    lane_candidates(
        conn,
        &l,
        QuestionRead::Admitted(LANE_ATTENTION_GROUP_ITEMS + 1),
        true,
        convert,
        &mut candidates,
        &mut unreadable,
    )?;
    candidates.sort_by(|a, b| {
        b.0.since_at_ns
            .cmp(&a.0.since_at_ns)
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    // The facts are taken over every candidate, before the cut.
    let readiness = candidates.iter().find_map(|(item, _)| match &item.kind {
        LaneAttentionKind::ReadyUnclosed { readiness, .. } => Some(*readiness),
        _ => None,
    });
    let stop_pending = candidates.iter().find_map(|(item, _)| match &item.kind {
        LaneAttentionKind::StopPending {
            destination_thread_id,
            pending_count,
        } if Some(destination_thread_id) == l.lead_thread_id.as_ref() => Some(*pending_count),
        _ => None,
    });
    let more = candidates.len() > LANE_ATTENTION_GROUP_ITEMS;
    Ok(Some(LaneAttentionGroup {
        lane_id: l.lane_id.clone(),
        management_revision: Some(l.management_revision),
        items: candidates
            .into_iter()
            .take(LANE_ATTENTION_GROUP_ITEMS)
            .map(|(_, value)| value)
            .collect(),
        more,
        unreadable,
        readiness,
        stop_pending,
    }))
}

/// One page of a lead's lanes in one read snapshot (it joins the caller's).
pub(crate) fn lead_groups<T>(
    conn: &Connection,
    lead: &str,
    after: Option<&str>,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
) -> Result<LeadAttentionRead<T>, StorageError> {
    id(lead)?;
    crate::repo::run_messages::read_snapshot(conn, || {
        let mut statement = conn.prepare(ELIGIBLE_PAGE)?;
        let batch = i64::try_from(LEAD_ATTENTION_PAGE_LANES).unwrap_or(i64::MAX);
        // Where the next batch of ids starts: only ever an id of this walk, never returned.
        let mut position = after.unwrap_or("").to_owned();
        let mut groups = Vec::new();
        let mut listed = 0;
        let mut unlisted = 0_usize;
        // Lanes without a group since the last group: counted once a later lane gets a group
        // or the lanes end. A page never ends on one, so its cursor, which is a lane id, only
        // ever names a lane that has a group.
        let mut withheld = 0_usize;
        let mut more = false;
        'walk: loop {
            let ids = statement
                .query_map(params![lead, position, batch], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let fetched = ids.len();
            for lane_id in ids {
                // The next lane is only an id: it is never derived. A page that has no group
                // yet goes on: there is no cursor that could skip the lanes it examined.
                let examined = groups.len() + unlisted + withheld;
                if !groups.is_empty()
                    && (examined >= LEAD_ATTENTION_PAGE_LANES
                        || listed >= LEAD_ATTENTION_PAGE_ITEM_TARGET)
                {
                    more = true;
                    break 'walk;
                }
                match group_of(conn, &lane_id, convert)? {
                    Some(group) => {
                        unlisted += std::mem::take(&mut withheld);
                        listed += group.items.len();
                        groups.push(group);
                    }
                    None => withheld += 1,
                }
                position = lane_id;
            }
            if fetched < LEAD_ATTENTION_PAGE_LANES {
                break;
            }
        }
        if !more {
            unlisted += withheld;
        }
        let next_after = more
            .then(|| groups.last().map(|group| group.lane_id.clone()))
            .flatten();
        Ok(LeadAttentionRead {
            groups,
            unlisted: u32::try_from(unlisted).unwrap_or(u32::MAX),
            next_after,
        })
    })
}

/// One lane's group in one read snapshot (it joins the caller's); `None` when the attention
/// read model does not list the lane.
pub(crate) fn lane_group<T>(
    conn: &Connection,
    lane_id: &str,
    convert: &dyn Fn(&LaneAttentionItem) -> Option<T>,
) -> Result<Option<LaneAttentionGroup<T>>, StorageError> {
    id(lane_id)?;
    crate::repo::run_messages::read_snapshot(conn, || {
        let eligible = conn
            .query_row(LANE_ELIGIBLE, [lane_id], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some();
        if !eligible {
            return Ok(None);
        }
        group_of(conn, lane_id, convert)
    })
}
pub(crate) fn attention(
    conn: &Connection,
    filter: LaneAttentionFilter,
    cursor: Option<String>,
    limit: usize,
) -> Result<LaneAttentionPage, StorageError> {
    id(&filter.lead_thread_id)?;
    if let Some(project) = &filter.project_id {
        id(project)?;
    }
    // A read transaction fixes every source query to the same SQLite snapshot.
    let tx = conn.unchecked_transaction()?;
    let all = items(&tx, &filter)?;
    let filter_hash = digest(&filter)?;
    let mut source=tx.prepare("SELECT l.lane_id,l.management_revision,l.brief_revision,l.request_revision,l.progress_epoch FROM lanes l JOIN threads t ON t.thread_id=l.thread_id WHERE l.lead_thread_id=?1 AND l.policy<>'detached' AND (?2 IS NULL OR t.project_id=?2) ORDER BY l.lane_id")?;
    let versions = source
        .query_map(params![filter.lead_thread_id, filter.project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, u64>(3)?,
                r.get::<_, u64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let revision = digest(&(&all, versions))?;
    let mut position = 0;
    if let Some(token) = cursor {
        if token.len() > 512 {
            return Err(err(LaneOperationError::StaleCursor));
        }
        let c: Cursor = parse(&token).map_err(|_| err(LaneOperationError::StaleCursor))?;
        if c.filter != filter_hash || c.snapshot != revision || c.position > all.len() {
            return Err(err(LaneOperationError::StaleCursor));
        }
        position = c.position;
    }
    let mut page = LaneAttentionPage {
        items: vec![],
        next_cursor: None,
        snapshot_revision: revision.clone(),
    };
    while position < all.len() && page.items.len() < limit.clamp(1, LANE_ATTENTION_MAX) {
        page.items.push(all[position].clone());
        page.next_cursor = (position + 1 < all.len())
            .then(|| {
                json(&Cursor {
                    filter: filter_hash.clone(),
                    snapshot: revision.clone(),
                    position: position + 1,
                })
            })
            .transpose()?;
        if json(&page)?.len() > LANE_ATTENTION_BYTES {
            page.items.pop();
            break;
        }
        position += 1;
    }
    if position < all.len() && page.items.is_empty() {
        return Err(err(LaneOperationError::InvalidInput));
    }
    page.next_cursor = (position < all.len())
        .then(|| {
            json(&Cursor {
                filter: filter_hash,
                snapshot: revision,
                position,
            })
        })
        .transpose()?;
    Ok(page)
}
