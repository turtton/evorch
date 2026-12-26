//! Whether a waiting report only points at questions its lane's lead is already told about,
//! so that its milestone would repeat their notices. Anything that cannot be proven counts
//! as not told: the milestone is then queued.
use super::*;
use crate::lanes::LaneRecord;
use crate::repo::user_questions;
use std::collections::HashMap;

/// Every reference (a question ID or a group ID) names only questions that each have their
/// own notice for the lane's current lead. A remote lead reads the federation journal, not
/// the outbox, so nothing is covered for it.
pub(super) fn question_refs_notified(
    conn: &Connection,
    lane: &LaneRecord,
    refs: &[String],
) -> Result<bool, StorageError> {
    let Some(lead) = lane.lead_thread_id.as_deref() else {
        return Ok(false);
    };
    if crate::repo::federation::peer_of_proxy(conn, lead)?.is_some() {
        return Ok(false);
    }
    let mut groups: HashMap<&str, Option<Vec<UserQuestion>>> = HashMap::new();
    for reference in refs {
        let single;
        let questions: &[UserQuestion] =
            if let Some(question) = user_questions::get(conn, reference)? {
                single = [question];
                &single
            } else if UserQuestion::group_id_prefix(reference).is_some() {
                if !groups.contains_key(reference.as_str()) {
                    let members = readable(user_questions::group_members(conn, reference))?;
                    groups.insert(reference, members.flatten());
                }
                match &groups[reference.as_str()] {
                    Some(members) => members,
                    None => return Ok(false),
                }
            } else {
                return Ok(false);
            };
        for question in questions {
            if !has_own_notice(conn, lane, lead, question)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `None` for a stored record that cannot be decoded. A database failure propagates.
fn readable<T>(result: Result<T, StorageError>) -> Result<Option<T>, StorageError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_data_decode_error() => Ok(None),
        Err(error) => Err(error),
    }
}

/// The question still waits for this lead, and the notice of its current route is either
/// acknowledged or pending in a form the next claim can deliver.
fn has_own_notice(
    conn: &Connection,
    lane: &LaneRecord,
    lead: &str,
    question: &UserQuestion,
) -> Result<bool, StorageError> {
    if question.answer.is_some() || question.cancelled {
        return Ok(false);
    }
    let Some(route) = readable(routing(conn, &question.id))?.flatten() else {
        return Ok(false);
    };
    if route.lane_id != lane.lane_id
        || route.management_revision != lane.management_revision
        || !matches!(&route.responder, QuestionResponder::Lead { thread_id } if thread_id == lead)
    {
        return Ok(false);
    }
    let kind = LaneNotificationKind::Question {
        question_id: question.id.clone(),
        routing_revision: route.routing_revision,
    };
    let (event_kind, key) = semantic(&kind)?;
    let row: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT notification_id,destination_thread_id,state,payload FROM lane_notifications WHERE source_kind='lane' AND source_key=?1 AND management_revision=?2 AND event_kind=?3 AND semantic_key=?4",
            params![lane.lane_id, lane.management_revision, event_kind, key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((notification_id, destination, state, payload)) = row else {
        return Ok(false);
    };
    if destination != lead {
        return Ok(false);
    }
    Ok(match state.as_str() {
        "acked" => true,
        // The next claim sets aside an unreceived notice it cannot decode, so such a row
        // must not stand in for the milestone too.
        "pending" => parse::<LaneNotification>(&payload).is_ok_and(|notice| {
            notice.notification_id == notification_id
                && notice.kind == kind
                && notice.lane_id == lane.lane_id
                && notice.management_revision == lane.management_revision
                && notice.destination_thread_id == lead
        }),
        _ => false,
    })
}
