use super::*;
pub(crate) fn current_close(
    conn: &Connection,
    lane_id: &str,
) -> Result<Option<LaneCloseResult>, StorageError> {
    let l = lane(conn, lane_id)?;
    if !l.policy.is_managed() {
        return Ok(None);
    }
    managed(conn, lane_id, l.management_revision, None)?;
    let payload: Option<String> = conn.query_row("SELECT c.payload FROM lanes l JOIN lane_closes c ON c.close_id=l.current_close_id WHERE l.lane_id=?1 AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)", [lane_id], |row| row.get(0)).optional()?;
    payload.as_deref().map(parse).transpose()
}
/// The verification target of `report` as the lane stands, from records the caller already
/// read: `Ok(None)` unless the lane is managed under a live lead and thread, and `report` is
/// its latest report, a Ready of the current management and brief. Only database failures are
/// errors.
pub(crate) fn target_of(
    conn: &Connection,
    l: &LaneRecord,
    report: &LaneReport,
) -> Result<Option<LaneVerificationTarget>, StorageError> {
    let Some(lead) = l
        .lead_thread_id
        .as_deref()
        .filter(|_| l.policy.is_managed())
    else {
        return Ok(None);
    };
    if report.report_seq != l.latest_report_seq
        || report.status != LaneStatus::Ready
        || report.management_revision != l.management_revision
        || report.brief_revision != l.brief_revision
    {
        return Ok(None);
    }
    let tombstoned: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id IN (?1,?2))",
        [lead, l.thread_id.as_str()],
        |r| r.get(0),
    )?;
    if tombstoned {
        return Ok(None);
    }
    Ok(Some(LaneVerificationTarget {
        lane_id: l.lane_id.clone(),
        management_revision: l.management_revision,
        brief_revision: l.brief_revision,
        ready_seq: report.report_seq,
        request_revision: request_revision(conn, &l.lane_id)?,
        artifact_fingerprint: report
            .artifact_revision
            .as_ref()
            .and_then(ArtifactRevision::fingerprint),
    }))
}
pub(crate) fn target(
    conn: &Connection,
    lane_id: &str,
) -> Result<LaneVerificationTarget, StorageError> {
    let l = lane(conn, lane_id)?;
    managed(conn, lane_id, l.management_revision, None)?;
    let report = crate::repo::lanes::report_at(conn, lane_id, l.latest_report_seq)?
        .ok_or_else(|| err(LaneOperationError::StaleReady))?;
    target_of(conn, &l, &report)?.ok_or_else(|| err(LaneOperationError::StaleReady))
}
fn compare(conn: &Connection, expected: &LaneVerificationTarget) -> Result<(), StorageError> {
    managed(conn, &expected.lane_id, expected.management_revision, None)?;
    let current = target(conn, &expected.lane_id)?;
    if current.artifact_fingerprint != expected.artifact_fingerprint {
        return Err(err(LaneOperationError::ArtifactChanged));
    }
    if current.ready_seq != expected.ready_seq {
        return Err(err(LaneOperationError::StaleReady));
    }
    if current != *expected {
        return Err(err(LaneOperationError::StaleVerification));
    }
    Ok(())
}
/// The lane's PR as the ledger stores it, read within the caller's transaction (no nested
/// thread_state transaction, no network). It reports what is missing instead of failing,
/// so a close can record the state it was decided in; it never decides anything.
pub(crate) fn pr_context(
    conn: &Connection,
    thread_id: &str,
) -> Result<LaneClosePrContext, StorageError> {
    let context = |status, evidence| LaneClosePrContext { status, evidence };
    // The primary link is the newest active one; the others are not read.
    let Some(link) = crate::repo::pull_requests::primary_link_id(conn, thread_id)?
        .map(|link_id| crate::repo::pull_requests::link_by_id(conn, link_id))
        .transpose()?
        .flatten()
    else {
        return Ok(context(LanePrContextStatus::NotLinked, None));
    };
    let Some(snapshot) = crate::repo::pull_requests::snapshots::get(conn, &link.key)? else {
        return Ok(context(LanePrContextStatus::NoSnapshot, None));
    };
    let failed = snapshot
        .last_attempt
        .as_ref()
        .is_some_and(|a| a.failure.is_some());
    let (Some(facts), Some(fetched_at_ns)) = (snapshot.facts.as_ref(), snapshot.fetched_at_ns)
    else {
        return Ok(context(
            if failed {
                LanePrContextStatus::LastFetchFailed
            } else {
                LanePrContextStatus::NoSnapshot
            },
            None,
        ));
    };
    let head = crate::repo::pull_requests::local_head_at(conn, thread_id, link.link_revision)?
        .map(|head| (head.head_sha, head.observed_at_ns));
    let evidence = LanePrEvidence {
        repository: link.key.repository,
        number: link.key.number,
        link_id: link.link_id,
        link_revision: link.link_revision,
        head_sha: facts.head_sha.clone(),
        success_seq: snapshot.success_seq,
        last_attempt_seq: snapshot.last_attempt.as_ref().map_or(0, |a| a.seq),
        fetched_at_ns,
        facts_digest: digest(facts)?,
        local_head_sha: head.as_ref().map(|(s, _)| s.clone()),
        local_head_observed_at_ns: head.map(|(_, at)| at),
    };
    Ok(context(
        if failed {
            LanePrContextStatus::LastFetchFailed
        } else {
            LanePrContextStatus::Available
        },
        Some(evidence),
    ))
}
/// Current ADR 0043 facts binding for a review. Missing or last-failed facts are
/// unavailable here; a close uses [`pr_context`] and is never refused for them.
pub(crate) fn pr_evidence(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<LanePrEvidence>, StorageError> {
    let context = pr_context(conn, thread_id)?;
    match context.status {
        LanePrContextStatus::NotLinked => Ok(None),
        LanePrContextStatus::Available => Ok(context.evidence),
        LanePrContextStatus::NoSnapshot | LanePrContextStatus::LastFetchFailed => {
            Err(err(LaneOperationError::EvidenceUnavailable))
        }
    }
}
pub(crate) fn verification(
    conn: &Connection,
    id: VerificationId,
) -> Result<Option<LaneVerification>, StorageError> {
    let s:Option<String>=conn.query_row("SELECT v.payload FROM lane_verifications v JOIN lanes l ON l.lane_id=v.lane_id WHERE verification_id=?1 AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND v.reviewer_run_id NOT IN (SELECT run_id FROM run_tombstones)",[id.to_string()],|r|r.get(0)).optional()?;
    s.as_deref().map(parse).transpose()
}
pub(crate) fn begin_verification(
    conn: &Connection,
    r: BeginLaneVerification,
) -> Result<LaneVerification, StorageError> {
    id(&r.reviewer_run_id)?;
    let tx = tx(conn)?;
    let l = managed(
        &tx,
        &r.target.lane_id,
        r.target.management_revision,
        Some(&r.lead_thread_id),
    )?;
    compare(&tx, &r.target)?;
    if r.caveats.len() > LANE_CAVEATS_MAX {
        return Err(err(LaneOperationError::InvalidInput));
    }
    for caveat in &r.caveats {
        id(caveat)?;
    }
    if let Some(old) = verification(&tx, r.verification_id)? {
        if old.target != r.target
            || old.reviewer_run_id != r.reviewer_run_id
            || old.pr_evidence != r.pr_evidence
        {
            return Err(err(LaneOperationError::OperationReused));
        }
        return Ok(old);
    }
    let used: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lane_verifications WHERE reviewer_run_id=?1)",
        [&r.reviewer_run_id],
        |row| row.get(0),
    )?;
    if used {
        return Err(err(LaneOperationError::OperationReused));
    }
    let v = LaneVerification {
        verification_id: r.verification_id,
        target: r.target,
        reviewer_run_id: r.reviewer_run_id,
        state: LaneVerificationState::Pending,
        pr_evidence: r.pr_evidence,
        criteria_count: u32::try_from(l.brief.acceptance_criteria.len()).ok(),
        caveats: r.caveats,
        submission: None,
        created_at_ns: r.at_ns,
        submitted_at_ns: None,
        completed_at_ns: None,
    };
    tx.execute("INSERT INTO lane_verifications(verification_id,lane_id,reviewer_run_id,payload) VALUES (?1,?2,?3,?4)",params![v.verification_id.to_string(),v.target.lane_id,v.reviewer_run_id,bounded(&v,32768)?])?;
    tx.commit()?;
    Ok(v)
}
fn save_verification(
    conn: &Connection,
    v: &LaneVerification,
    old: LaneVerificationState,
) -> Result<(), StorageError> {
    if conn.execute("UPDATE lane_verifications SET payload=?2 WHERE verification_id=?1 AND json_extract(payload,'$.state')=?3",params![v.verification_id.to_string(),bounded(v,32768)?,json(&old)?.trim_matches('"')])?!=1 {return Err(err(LaneOperationError::AlreadySubmitted));}
    Ok(())
}
pub(crate) fn submit(
    conn: &Connection,
    verification_id: VerificationId,
    run_id: &str,
    result: LaneVerificationSubmission,
    at: i64,
) -> Result<LaneVerification, StorageError> {
    let tx = tx(conn)?;
    let mut v = verification(&tx, verification_id)?
        .ok_or_else(|| err(LaneOperationError::VerificationMissing))?;
    if v.reviewer_run_id != run_id {
        return Err(err(LaneOperationError::NotResponder));
    }
    if v.state != LaneVerificationState::Pending {
        return Err(err(LaneOperationError::AlreadySubmitted));
    }
    // A review is advisory. It is judged against the criteria it was started with and is
    // kept even when the lane's request, brief or artifact moved on while it ran; the
    // reviewer identity, state and tombstone checks above still apply.
    let l = lane(&tx, &v.target.lane_id)?;
    let criteria = v
        .criteria_count
        .map_or(l.brief.acceptance_criteria.len(), |n| n as usize);
    id(&result.result_ref)?;
    if result.result_digest.len() != 64
        || !result.result_digest.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(err(LaneOperationError::InvalidInput));
    }
    let mut indices = std::collections::HashSet::new();
    if result.checks.len() != criteria {
        return Err(err(LaneOperationError::VerificationRejected));
    }
    for c in &result.checks {
        if c.criterion_index as usize >= criteria
            || !indices.insert(c.criterion_index)
            || c.evidence_refs.len() > 8
            || (c.passed && c.evidence_refs.is_empty())
            || (result.verdict == LaneVerificationVerdict::Approved && !c.passed)
        {
            return Err(err(LaneOperationError::VerificationRejected));
        }
        for reference in &c.evidence_refs {
            id(reference)?;
        }
    }
    v.submission = Some(result);
    v.state = LaneVerificationState::Submitted;
    v.submitted_at_ns = Some(at);
    save_verification(&tx, &v, LaneVerificationState::Pending)?;
    tx.commit()?;
    Ok(v)
}
/// Requires the recorded Reviewer run's durable normal terminal snapshot, not
/// merely a successful submit. Runtime persists that snapshot before this call.
pub(crate) fn complete_verification(
    conn: &Connection,
    verification_id: VerificationId,
    run_id: &str,
    at: i64,
) -> Result<LaneVerification, StorageError> {
    let tx = tx(conn)?;
    let mut v = verification(&tx, verification_id)?
        .ok_or_else(|| err(LaneOperationError::VerificationMissing))?;
    if v.reviewer_run_id != run_id {
        return Err(err(LaneOperationError::NotResponder));
    }
    if v.state == LaneVerificationState::Completed {
        return Ok(v);
    }
    if v.state != LaneVerificationState::Submitted || v.submission.is_none() {
        return Err(err(LaneOperationError::ReviewerIncomplete));
    }
    let done:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM run_contexts WHERE run_id=?1 AND role='Reviewer' AND terminal_phase='Done' AND updated_at_ns>=?2)",params![run_id,v.submitted_at_ns],|r|r.get(0))?;
    if !done {
        return Err(err(LaneOperationError::ReviewerIncomplete));
    }
    v.state = LaneVerificationState::Completed;
    v.completed_at_ns = Some(at);
    save_verification(&tx, &v, LaneVerificationState::Submitted)?;
    tx.commit()?;
    Ok(v)
}
/// Root of the lead thread must be the caller's, checked inside the close transaction
/// so a Stop or restart that replaced the root cannot be raced.
fn is_lead_root(conn: &Connection, thread: &str, root: &str) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads t WHERE t.thread_id=?1 AND t.root_run_id=?2
         AND t.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
         AND ?2 NOT IN (SELECT run_id FROM run_tombstones))",
        params![thread, root],
        |r| r.get(0),
    )?)
}
/// The latest report, which is the only Ready a close may be about.
fn latest_report(conn: &Connection, l: &LaneRecord) -> Result<Option<LaneReport>, StorageError> {
    if l.latest_report_seq == 0 {
        return Ok(None);
    }
    crate::repo::lanes::report_at(conn, &l.lane_id, l.latest_report_seq)
}
/// A Reviewer that ended without a complete submission (failed, cancelled, or finished
/// without submitting) leaves its verification Incomplete, so the lane is not shown as
/// still under review. A completed review is never changed.
pub(crate) fn incomplete_verification(
    conn: &Connection,
    verification_id: VerificationId,
    run_id: &str,
) -> Result<LaneVerification, StorageError> {
    let tx = tx(conn)?;
    let mut v = verification(&tx, verification_id)?
        .ok_or_else(|| err(LaneOperationError::VerificationMissing))?;
    if v.reviewer_run_id != run_id {
        return Err(err(LaneOperationError::NotResponder));
    }
    let old = v.state;
    if !matches!(
        old,
        LaneVerificationState::Pending | LaneVerificationState::Submitted
    ) {
        return Ok(v);
    }
    v.state = LaneVerificationState::Incomplete;
    save_verification(&tx, &v, old)?;
    tx.commit()?;
    Ok(v)
}
pub(crate) fn close_context(
    conn: &Connection,
    lane_id: &str,
) -> Result<LaneCloseContext, StorageError> {
    let l = lane(conn, lane_id)?;
    managed(conn, lane_id, l.management_revision, None)?;
    let ready = latest_report(conn, &l)?.filter(|r| {
        r.status == LaneStatus::Ready && r.management_revision == l.management_revision
    });
    Ok(LaneCloseContext {
        lane_id: l.lane_id,
        management_revision: l.management_revision,
        request_revision: conn.query_row(
            "SELECT request_revision FROM lanes WHERE lane_id=?1",
            [lane_id],
            |r| r.get(0),
        )?,
        brief_revision: l.brief_revision,
        latest_ready_seq: ready.as_ref().map(|r| r.report_seq),
        ready_brief_revision: ready.map(|r| r.brief_revision),
    })
}
/// The terminal phase of a verification's Reviewer run.
pub(crate) const REVIEWER_PHASE: &str =
    "SELECT terminal_phase FROM run_contexts WHERE run_id=?1 AND role='Reviewer'";
/// What a verification's durable state means now. A Reviewer that already ended is not
/// "under way" even when the termination was never written back (a crash between the
/// run's final snapshot and the update), so this reads the run's own record. It only
/// derives: reading attention changes nothing.
pub(crate) fn derived_state(
    conn: &Connection,
    v: &LaneVerification,
) -> Result<LaneVerificationState, StorageError> {
    if !matches!(
        v.state,
        LaneVerificationState::Pending | LaneVerificationState::Submitted
    ) {
        return Ok(v.state);
    }
    let phase: Option<String> = conn
        .query_row(REVIEWER_PHASE, [&v.reviewer_run_id], |r| r.get(0))
        .optional()?;
    Ok(match (phase.as_deref(), v.state, v.submission.is_some()) {
        (Some("Done"), LaneVerificationState::Submitted, true) => LaneVerificationState::Completed,
        (Some("Done" | "Error" | "Stopped"), _, _) => LaneVerificationState::Incomplete,
        _ => v.state,
    })
}
fn review_snapshot(
    conn: &Connection,
    lane_id: &str,
    id: VerificationId,
    ready: Option<&LaneReport>,
    brief_revision: u64,
) -> Result<LaneCloseReview, StorageError> {
    let v = verification(conn, id)?.ok_or_else(|| err(LaneOperationError::VerificationMissing))?;
    if v.target.lane_id != lane_id {
        return Err(err(LaneOperationError::InvalidInput));
    }
    let targets_this_ready = ready.is_some_and(|r| {
        v.target.ready_seq == r.report_seq && v.target.brief_revision == brief_revision
    });
    Ok(LaneCloseReview {
        verification_id: v.verification_id,
        reviewer_run_id: v.reviewer_run_id.clone(),
        // As lane attention sees it: a Reviewer that already ended (failed, cancelled,
        // stopped, or finished without submitting) is not recorded as still running.
        state: derived_state(conn, &v)?,
        verdict: v.submission.as_ref().map(|s| s.verdict),
        result_ref: v.submission.as_ref().map(|s| s.result_ref.clone()),
        result_digest: v.submission.as_ref().map(|s| s.result_digest.clone()),
        targets_this_ready,
        pr_evidence: v.pr_evidence,
        caveats: v.caveats,
        artifact_rechecked_at_close: false,
    })
}
pub(crate) fn close_lane(
    conn: &Connection,
    r: CloseLane,
) -> Result<(LaneCloseResult, Vec<crate::reminders::ReminderChange>), StorageError> {
    let tx = tx(conn)?;
    let mut cancelled = Vec::new();
    let result = close_lane_in(&tx, r, CloseArchive::Explicit, &mut cancelled)?;
    tx.commit()?;
    Ok((result, cancelled))
}
/// Decides the archive of the first lane whose closed-lane grace ended at `cutoff_ns` (the same
/// candidate rule as the read-only probe, chosen again inside the transaction). The archive time
/// is `now_ns`, never before the close itself. The lane is marked pending for the projection.
pub(crate) fn archive_due_close(
    conn: &Connection,
    cutoff_ns: i64,
    now_ns: i64,
) -> Result<Option<String>, StorageError> {
    let tx = tx(conn)?;
    let Some(lane): Option<String> = tx
        .prepare_cached(crate::sidebar_projection::DUE_LANE_CLOSE)?
        .query_row([cutoff_ns], |row| row.get(0))
        .optional()?
    else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE lanes SET close_archived_at_ns=MAX(?2,explicit_close_at_ns),close_projection_pending=1 WHERE lane_id=?1",
        params![lane, now_ns],
    )?;
    tx.commit()?;
    Ok(Some(lane))
}
pub(crate) enum CloseArchive {
    Explicit,
    Maintenance,
}

/// The close itself, inside a transaction the caller owns and commits. Everything a
/// close records (the close row, `current_close_id`, the Closed notification) is
/// written here, so a caller that batches several closes keeps them atomic without a
/// second copy of the transition. An explicit close also cancels the undelivered reminders
/// an agent registered on the lane's thread (`cancelled` lists them); a user's stay, held while
/// the close stands. A maintenance close touches no reminder.
pub(crate) fn close_lane_in(
    tx: &Connection,
    r: CloseLane,
    archive: CloseArchive,
    cancelled: &mut Vec<crate::reminders::ReminderChange>,
) -> Result<LaneCloseResult, StorageError> {
    let note = r.note.trim();
    if note.is_empty() || note.len() > LANE_CLOSE_NOTE_MAX_BYTES {
        return Err(err(LaneOperationError::InvalidInput));
    }
    let valid_shape = match &r.closer {
        LaneCloser::Lead { .. } | LaneCloser::ExternalLead { .. } => {
            r.kind == LaneCloseKind::LeadClosed && r.ready_seq.is_some()
        }
        LaneCloser::Human { .. } => r.kind != LaneCloseKind::LeadClosed,
    };
    if !valid_shape || r.ready_seq == Some(0) {
        return Err(err(LaneOperationError::InvalidInput));
    }
    let (lead, closed_by) = match &r.closer {
        LaneCloser::Lead {
            thread_id,
            root_run_id,
        } => (
            Some(thread_id.as_str()),
            LaneCloseActor::Lead {
                thread_id: thread_id.clone(),
                root_run_id: root_run_id.clone(),
            },
        ),
        LaneCloser::ExternalLead {
            proxy_thread_id,
            peer_id,
        } => (
            Some(proxy_thread_id.as_str()),
            LaneCloseActor::Lead {
                thread_id: proxy_thread_id.clone(),
                root_run_id: crate::repo::federation::external_run_id(peer_id),
            },
        ),
        LaneCloser::Human { surface, client_id } => {
            id(surface)?;
            if let Some(client_id) = client_id {
                id(client_id)?;
            }
            (
                None,
                LaneCloseActor::Human {
                    surface: surface.clone(),
                    client_id: client_id.clone(),
                },
            )
        }
    };
    let l = managed(tx, &r.lane_id, r.expected_management_revision, lead)?;
    if let LaneCloser::Lead {
        thread_id,
        root_run_id,
    } = &r.closer
        && !is_lead_root(tx, thread_id, root_run_id)?
    {
        return Err(err(LaneOperationError::NotCurrentLead));
    }
    if let LaneCloser::ExternalLead { peer_id, .. } = &r.closer
        && !crate::repo::federation::is_active_for(tx, peer_id, &r.lane_id)?
    {
        return Err(err(LaneOperationError::NotCurrentLead));
    }
    // The report the close is about. A lead may only close the latest Ready that was
    // reported for the current brief; a human may also end a lane that has none.
    let report = latest_report(tx, &l)?;
    let ready = match (r.ready_seq, report) {
        (Some(seq), Some(report)) => {
            if report.report_seq != seq
                || report.status != LaneStatus::Ready
                || report.management_revision != l.management_revision
            {
                return Err(err(LaneOperationError::StaleReady));
            }
            if r.kind == LaneCloseKind::LeadClosed && report.brief_revision != l.brief_revision {
                return Err(err(LaneOperationError::StaleBrief));
            }
            Some(report)
        }
        (Some(_), None) => return Err(err(LaneOperationError::StaleReady)),
        (None, _) => None,
    };
    let request_revision: u64 = tx.query_row(
        "SELECT request_revision FROM lanes WHERE lane_id=?1",
        [&l.lane_id],
        |row| row.get(0),
    )?;
    if request_revision != r.expected_request_revision {
        return Err(err(LaneOperationError::StaleRequest));
    }
    let review = r
        .verification_id
        .map(|id| review_snapshot(tx, &l.lane_id, id, ready.as_ref(), l.brief_revision))
        .transpose()?;
    let current: Option<String> = tx.query_row(
        "SELECT current_close_id FROM lanes WHERE lane_id=?1",
        [&l.lane_id],
        |row| row.get(0),
    )?;
    // A retry (same revisions, same Ready) returns the close that stands; any later
    // input, report, brief or management change has cleared it and bumped a revision,
    // so a late retry is rejected above instead of closing again. The first closer's
    // record is returned unchanged, whoever retries.
    if let Some(current) = current {
        let payload: String = tx.query_row(
            "SELECT payload FROM lane_closes WHERE close_id=?1",
            [current],
            |row| row.get(0),
        )?;
        let mut prior: LaneCloseResult = parse(&payload)?;
        prior.outcome = LaneCloseOutcome::AlreadyClosed;
        return Ok(prior);
    }
    let close_id = format!(
        "lc-{}",
        digest(&(
            &l.lane_id,
            r.kind.as_str(),
            l.management_revision,
            request_revision,
            r.ready_seq
        ))?
    );
    // Only an explicit close ends the lane for good. A maintenance close leaves its
    // instructions queued and records no count.
    let withdrawn_instructions = match archive {
        CloseArchive::Explicit => Some(crate::repo::lane_instructions::withdraw_undelivered(
            tx, &l.lane_id,
        )?),
        CloseArchive::Maintenance => None,
    };
    let result = LaneCloseResult {
        lane_id: l.lane_id.clone(),
        close_id,
        kind: r.kind,
        ready_seq: ready.as_ref().map(|x| x.report_seq),
        closed_revision: request_revision,
        management_revision: l.management_revision,
        brief_revision: l.brief_revision,
        report_brief_revision: ready.as_ref().map(|x| x.brief_revision),
        artifact_refs: ready
            .as_ref()
            .map(|x| x.artifact_refs.clone())
            .unwrap_or_default(),
        artifact_revision: ready.as_ref().and_then(|x| x.artifact_revision.clone()),
        note: note.to_owned(),
        review,
        pr_context: Some(pr_context(tx, &l.thread_id)?),
        closed_by: Some(closed_by),
        at_ns: r.at_ns,
        outcome: LaneCloseOutcome::Closed,
        withdrawn_instructions,
    };
    tx.execute(
        "INSERT INTO lane_closes(close_id,lane_id,verification_id,kind,payload) VALUES (?1,?2,?3,?4,?5)",
        params![
            result.close_id,
            l.lane_id,
            r.verification_id.map(|id| id.to_string()),
            r.kind.as_str(),
            bounded(&result, 32768)?,
        ],
    )?;
    crate::repo::cloud_environments::request_destroy_on_close(
        tx,
        &l.thread_id,
        &result.close_id,
        r.at_ns,
    )?;
    // An explicit close starts the grace before the lane is archived; the history row stays
    // without a reason. A maintenance close has no grace start and never archives.
    tx.execute(
        "UPDATE lanes SET current_close_id=?2,explicit_close_at_ns=?3 WHERE lane_id=?1",
        params![
            l.lane_id,
            result.close_id,
            matches!(archive, CloseArchive::Explicit).then_some(r.at_ns),
        ],
    )?;
    // Offline maintenance closes only what its preview listed, and reminders are not in it.
    if matches!(archive, CloseArchive::Explicit) {
        cancelled.extend(crate::repo::reminders::cancel_agent_for_thread(
            tx,
            &l.thread_id,
        )?);
    }
    // A lead's own close is confirmed by its tool result, so it queues no notice to itself;
    // a person's close and a remote lead's terminal journal row still do. The close wakes
    // nothing else and stops nothing.
    let destination = l
        .lead_thread_id
        .clone()
        .ok_or_else(|| err(LaneOperationError::NotAttached))?;
    if let LaneCloser::Lead { thread_id, .. } = &r.closer
        && *thread_id == destination
    {
        return Ok(result);
    }
    crate::repo::lane_delivery::enqueue(
        tx,
        LaneNotification {
            notification_id: String::new(),
            lane_id: l.lane_id,
            management_revision: l.management_revision,
            source_thread_id: l.thread_id,
            destination_thread_id: destination,
            kind: LaneNotificationKind::Closed {
                close_id: result.close_id.clone(),
            },
            report_seq: result.ready_seq,
            created_at_ns: r.at_ns,
        },
    )?;
    Ok(result)
}
/// How many instructions the named close withdrew, as its record says. A record that cannot
/// answer is [`CloseWithdrawal::Unreadable`] rather than an error, so that the notice naming it
/// is still delivered. Only a failure of the database itself is an error.
pub(crate) fn close_withdrawal(
    conn: &Connection,
    close_id: &str,
) -> Result<CloseWithdrawal, StorageError> {
    let read = conn
        .query_row(
            "SELECT payload FROM lane_closes WHERE close_id=?1",
            [close_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(StorageError::from);
    let payload = match read {
        Ok(payload) => payload,
        Err(e) if e.is_data_decode_error() => None,
        Err(e) => return Err(e),
    };
    // Read as a JSON value: SQLite's json_extract would turn `true` into 1.
    let record = payload.and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok());
    let Some(serde_json::Value::Object(record)) = record else {
        return Ok(CloseWithdrawal::Unreadable);
    };
    Ok(match record.get("withdrawn_instructions") {
        None | Some(serde_json::Value::Null) => CloseWithdrawal::NotCounted,
        Some(count) => count
            .as_u64()
            .map_or(CloseWithdrawal::Unreadable, CloseWithdrawal::Count),
    })
}

/// Questions raised by the lane's own runs (its root and every run under it) that nobody has
/// answered and nobody cancelled. Unlike the attention list this does not wait for a question to be forwarded to
/// the lead: a person ending the lane needs to know about every one of them. A question whose
/// run was deleted is not counted, which is the ledger's only form of cancellation. Each
/// question is one row, so it is counted once however it is routed.
fn open_question_count(conn: &Connection, lane: &LaneRecord) -> Result<u64, StorageError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM user_questions q WHERE q.answered=0 AND q.cancelled=0 \
         AND (q.root_run_id=?2 \
              OR q.run_id IN (SELECT run_id FROM thread_runs WHERE thread_id=?1) \
              OR q.root_run_id IN (SELECT root_run_id FROM thread_runs WHERE thread_id=?1)) \
         AND q.run_id NOT IN (SELECT run_id FROM run_tombstones) \
         AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)",
        rusqlite::params![
            lane.thread_id,
            lane.root_run_id.as_deref().unwrap_or_default()
        ],
        |row| row.get(0),
    )?)
}

/// Everything a person reads before ending a lane, from one snapshot of the ledger, with the
/// revisions a close then compares. Read only: it observes no artifact, Git or GitHub state.
pub(crate) fn close_preview(
    conn: &Connection,
    lane_id: &str,
) -> Result<LaneClosePreview, StorageError> {
    let context = close_context(conn, lane_id)?;
    let lane = lane(conn, lane_id)?;
    let ready = match context.latest_ready_seq {
        Some(_) => latest_report(conn, &lane)?,
        None => None,
    };
    let readiness = ready
        .as_ref()
        .map(|report| ready_readiness(conn, &lane, report))
        .transpose()?;
    let open_question_count = open_question_count(conn, &lane)?;
    Ok(LaneClosePreview {
        open_question_count,
        context,
        pr_context: pr_context(conn, &lane.thread_id)?,
        current_close: current_close(conn, lane_id)?,
        lane,
        ready,
        readiness,
    })
}
