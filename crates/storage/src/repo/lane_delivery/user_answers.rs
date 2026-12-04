//! Host answer bodies are resolved only for presentation, never copied into the outbox.
use super::*;
use crate::repo::user_questions::MAX_ANSWER_BYTES;
use std::collections::HashMap;

pub(super) fn presentation_reservation(
    conn: &Connection,
    destination: &str,
    notice: &LaneNotification,
) -> Result<usize, StorageError> {
    if !matches!(notice.kind, LaneNotificationKind::UserAnswered { .. }) {
        return Ok(0);
    }
    // A stored answer is immutable. Deletion or a fence can only take it away.
    // If already unavailable, reserve enough even if the record can be read later.
    let bytes = resolve(conn, destination, notice)?.map_or(MAX_ANSWER_BYTES, |s| s.len());
    Ok(bytes + LANE_USER_ANSWER_FRAME_RESERVE_BYTES)
}

pub(crate) fn unreceived_user_answers(
    conn: &Connection,
    claim: &LaneDeliveryClaim,
    now_ns: i64,
) -> Result<HashMap<String, String>, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    check_claim(&tx, claim, now_ns)?;
    let received = receipt_ids(&tx, claim)?;
    let mut answers = HashMap::new();
    for notice in &claim.notifications {
        if !received.contains(&notice.notification_id)
            && let Some(answer) = resolve(&tx, &claim.destination_thread_id, notice)?
        {
            answers.insert(notice.notification_id.clone(), answer);
        }
    }
    tx.commit()?;
    Ok(answers)
}

/// `None` is a terminal informational fallback, not a failure to read storage.
/// The caller must be selecting pending rows or have authorized the exact claim.
fn resolve(
    conn: &Connection,
    destination: &str,
    notice: &LaneNotification,
) -> Result<Option<String>, StorageError> {
    let LaneNotificationKind::UserAnswered {
        question_id,
        routing_revision,
    } = &notice.kind
    else {
        return Ok(None);
    };
    if notice.destination_thread_id != destination {
        return Ok(None);
    }
    let Some(current) = crate::repo::lanes::get(conn, &notice.lane_id)? else {
        return Ok(None);
    };
    if !current.policy.is_managed()
        || current.lead_thread_id.as_deref() != Some(destination)
        || current.management_revision != notice.management_revision
        || current.thread_id != notice.source_thread_id
    {
        return Ok(None);
    }
    // Match the canonical route and the *owner*, not any inherited recipient.
    // Management revision on an answered route is historical; a same-lead
    // policy change only advances the revision of the live notice.
    let stored: Option<(String, String, String)> = conn
        .prepare_cached(
            "SELECT r.payload, r.operation_json, q.payload FROM lane_question_routes r
             JOIN user_questions q ON q.id=r.question_id
               AND q.run_id=r.requester_run_id AND q.root_run_id=r.requester_root_run_id
             WHERE r.question_id=?1 AND r.lane_id=?2 AND r.requester_thread_id=?3
               AND r.routing_revision=?4 AND r.responder_thread_id IS NULL
               AND r.operation_json IS NOT NULL AND q.answered=1 AND q.cancelled=0
               AND q.run_id NOT IN (SELECT run_id FROM run_tombstones)
               AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)",
        )?
        .query_row(
            params![
                question_id,
                notice.lane_id,
                notice.source_thread_id,
                routing_revision
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((route, operation, question)) = stored else {
        return Ok(None);
    };
    // Malformed or mismatching record data cannot authorize a disclosure. SQL
    // failures, in contrast, propagate so the batch is retried without receipts.
    let (
        Ok(route),
        Ok((actor, _, before_routing, LaneQuestionAction::RouteToUser { .. })),
        Ok(question),
    ) = (
        parse::<QuestionRouting>(&route),
        parse::<(String, u64, u64, LaneQuestionAction)>(&operation),
        parse::<UserQuestion>(&question),
    )
    else {
        return Ok(None);
    };
    if actor != destination
        // Routing and then answering each advance the routing revision once.
        || before_routing.checked_add(2) != Some(*routing_revision)
        || route.question_id != *question_id
        || route.lane_id != notice.lane_id
        || route.requester.thread_id != notice.source_thread_id
        || route.routing_revision != *routing_revision
        || route.responder != QuestionResponder::User
        || question.id != *question_id
        || question.run_id != route.requester.run_id
        || question.root_run_id != route.requester.root_run_id
        || question.routing_revision != *routing_revision
        || question.cancelled
        || !matches!(question.answer_origin, Some(AnswerOrigin::Host { .. }))
    {
        return Ok(None);
    }
    Ok(question
        .answer
        .filter(|text| !text.trim().is_empty() && text.len() <= MAX_ANSWER_BYTES))
}
