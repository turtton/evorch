//! Whether a waiting report only points at questions its lane's lead is already told about,
//! so that its milestone would repeat their notices. Anything that cannot be proven counts
//! as not told: the milestone is then queued.
use super::question_groups::{Tier, presentation_tier};
use super::*;
use crate::lanes::LaneRecord;
use crate::repo::user_questions;
use std::collections::HashMap;

/// Groups read by one call; `None` for one that is unknown or cannot be read.
type Groups = HashMap<String, Option<Vec<UserQuestion>>>;

/// Every reference (a question ID or a group ID) names only questions that the lane's current
/// lead has a notice for: their own, or their group's. A remote lead reads the federation
/// journal, not the outbox, so nothing is covered for it.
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
    let mut groups = Groups::new();
    for reference in refs {
        let questions = if let Some(question) = user_questions::get(conn, reference)? {
            vec![question]
        } else if UserQuestion::group_id_prefix(reference).is_some() {
            match group(conn, &mut groups, reference)? {
                Some(members) => members.to_vec(),
                None => return Ok(false),
            }
        } else {
            return Ok(false);
        };
        for question in &questions {
            if !has_own_notice(conn, lane, lead, question)?
                && !has_group_notice(conn, lane, lead, &mut groups, question)?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn group<'a>(
    conn: &Connection,
    groups: &'a mut Groups,
    group_id: &str,
) -> Result<Option<&'a [UserQuestion]>, StorageError> {
    if !groups.contains_key(group_id) {
        let members = readable(user_questions::group_members(conn, group_id))?;
        groups.insert(group_id.into(), members.flatten());
    }
    Ok(groups.get(group_id).and_then(Option::as_deref))
}

/// The one notice of the question's group, naming its first member, stands for every member:
/// it covers them while the whole group still waits for this lead at the route the notice
/// was made for, is small enough to be presented with it, and no other member has a notice
/// of its own at that route. Rows written one per member (by an earlier build) have such
/// notices, and they never presented the group.
fn has_group_notice(
    conn: &Connection,
    lane: &LaneRecord,
    lead: &str,
    groups: &mut Groups,
    question: &UserQuestion,
) -> Result<bool, StorageError> {
    let Some(members) = group(conn, groups, &question.group_id)? else {
        return Ok(false);
    };
    let Some((first, rest)) = members.split_first() else {
        return Ok(false);
    };
    if !members.iter().any(|member| member.id == question.id)
        || !has_own_notice(conn, lane, lead, first)?
    {
        return Ok(false);
    }
    let routing_revision = first.routing_revision;
    for member in members {
        if member.answer.is_some() || member.cancelled {
            return Ok(false);
        }
        let Some(route) = readable(routing(conn, &member.id))?.flatten() else {
            return Ok(false);
        };
        if route.lane_id != lane.lane_id
            || route.management_revision != lane.management_revision
            || route.routing_revision != routing_revision
            || !matches!(&route.responder, QuestionResponder::Lead { thread_id } if thread_id == lead)
        {
            return Ok(false);
        }
    }
    let keys = rest
        .iter()
        .map(|member| {
            semantic(&LaneNotificationKind::Question {
                question_id: member.id.clone(),
                routing_revision,
            })
            .map(|(_, key)| key)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Any state and management revision: a restamp changes neither the key nor the
    // destination, and notices are never deleted while their lane exists.
    let per_member: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM lane_notifications WHERE source_kind='lane' AND source_key=?1 AND event_kind='question' AND destination_thread_id=?2 AND semantic_key IN (SELECT value FROM json_each(?3)))",
        params![lane.lane_id, lead, json(&keys)?],
        |r| r.get(0),
    )?;
    Ok(!per_member && presentation_tier(members) != Tier::ReferenceOnly)
}

/// `None` for a stored record that cannot be decoded. A database failure propagates.
pub(super) fn readable<T>(result: Result<T, StorageError>) -> Result<Option<T>, StorageError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_data_decode_error() => Ok(None),
        Err(error) => Err(error),
    }
}

/// The question still waits for this lead, and the notice of its current route is
/// acknowledged, provably received, or pending in a form the next claim can deliver.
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
    let mut statement = conn.prepare(&format!(
        "SELECT {LANE_ROW_COLUMNS},n.state,n.receipt_prompt_id IS NOT NULL,
           EXISTS(SELECT 1 FROM host_input_receipts r WHERE r.prompt_id=n.receipt_prompt_id AND {proof}),
           EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='{prefix}'||n.notification_id)
         FROM lane_notifications n WHERE n.source_kind='lane' AND n.source_key=?1 AND n.management_revision=?2 AND n.event_kind=?3 AND n.semantic_key=?4",
        prefix = LaneNotification::RECEIPT_PREFIX,
        proof = receipt_proof_sql(
            LaneNotification::RECEIPT_PREFIX,
            LaneNotification::PROVENANCE_KIND
        ),
    ))?;
    let mut rows = statement.query(params![
        lane.lane_id,
        lane.management_revision,
        event_kind,
        key
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let columns = LaneRowColumns::read(row, 0)?;
    if columns.destination_thread_id.as_deref() != Some(lead) {
        return Ok(false);
    }
    let state: Option<String> = column(row, 7)?;
    let received: bool = row.get(8)?;
    let proven: bool = row.get(9)?;
    let taken: bool = row.get(10)?;
    Ok(match state.as_deref() {
        Some("acked") => true,
        Some("pending") if received => proven,
        // The next claim does not deliver one whose receipt ID is taken, and sets aside one it
        // cannot read, so neither may stand in for the milestone.
        Some("pending") => {
            !taken
                && read_lane_row(&columns, None).is_ok_and(|notice| {
                    notice.kind == kind
                        && notice.lane_id == lane.lane_id
                        && notice.management_revision == lane.management_revision
                        && notice.destination_thread_id == lead
                })
        }
        _ => false,
    })
}
