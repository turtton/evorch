use super::*;
use crate::lane_delivery::LANE_QUESTIONS_PAGE_BYTES;
use crate::repo::lane_delivery::{
    LANE_ROW_COLUMNS, LaneLedgerLink, LaneRowColumns, OutboxNotice, read_lane_row,
};
use event_bus::UserQuestion;
use event_bus::lane::{
    LaneNotification, LaneNotificationKind, LaneNudgeState, LaneStallEpisode, QuestionResponder,
    QuestionRouting,
};

/// A decode failure of a record a strict operation must carry over is a refusal of that
/// operation (`lane_records_unreadable`); a database failure is not damage and propagates.
pub(super) fn strict_read<T>(result: Result<T, StorageError>) -> Result<T, StorageError> {
    result.map_err(strict_error)
}
fn strict_error(error: StorageError) -> StorageError {
    if error.is_data_decode_error() {
        unreadable()
    } else {
        error
    }
}

/// A question that now belongs to the new lead and needs a notice.
pub(super) struct MovedQuestion {
    question_id: String,
    group_id: String,
    group_index: u32,
    routing_revision: u64,
}

type QuestionRow = (String, String, String, bool, String, String);

pub(super) fn questions(
    c: &Connection,
    old: &LaneRecord,
    new: &LaneRecord,
    strict: bool,
) -> Result<Vec<MovedQuestion>, StorageError> {
    use crate::repo::user_questions::NEW_FORMAT_Q;
    // A strict operation looks at every unanswered route of the lane (including those of
    // an older format) so that none is passed over unseen; the others skip what the page
    // readers skip.
    let format_filter = if strict {
        String::new()
    } else {
        format!("AND {NEW_FORMAT_Q}")
    };
    let mut s=c.prepare(&format!("SELECT r.question_id,r.lane_id,q.id,({NEW_FORMAT_Q}),r.payload,q.payload FROM lane_question_routes r JOIN user_questions q ON q.id=r.question_id WHERE r.lane_id=?1 AND q.answered=0 AND q.cancelled=0 {format_filter} AND r.requester_run_id NOT IN (SELECT run_id FROM run_tombstones) AND r.requester_root_run_id NOT IN (SELECT run_id FROM run_tombstones) AND r.requester_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)"))?;
    let rows = s
        .query_map([&old.lane_id], |r| {
            Ok::<QuestionRow, _>((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>();
    let rows = if strict {
        strict_read(rows.map_err(Into::into))?
    } else {
        rows?
    };
    let mut decoded = Vec::with_capacity(rows.len());
    for (route_id, lane_id, question_id, current_format, route, q) in rows {
        let (route, q): (QuestionRouting, UserQuestion) = if strict {
            if !current_format {
                return Err(unreadable());
            }
            let route: QuestionRouting = strict_read(parse(&route))?;
            let q: UserQuestion = strict_read(parse(&q))?;
            // The row, not its payload, says which row this is.
            if route.question_id != route_id || route.lane_id != lane_id || q.id != question_id {
                return Err(unreadable());
            }
            // Nothing may be done to part of a group.
            match crate::repo::user_questions::group_members(c, &q.group_id) {
                Ok(Some(_)) => {}
                Ok(None) => return Err(unreadable()),
                Err(e) => return Err(strict_error(e)),
            }
            (route, q)
        } else {
            (parse(&route)?, parse(&q)?)
        };
        decoded.push((route_id, question_id, route, q));
    }
    let mut moved = Vec::new();
    for (route_id, question_id, mut route, mut q) in decoded {
        let moves_to_new_lead = new.policy.is_managed()
            && new.lead_thread_id != old.lead_thread_id
            && matches!(&route.responder, QuestionResponder::Lead { thread_id }
                if Some(thread_id) == old.lead_thread_id.as_ref());
        // A lead manages the lane under Attached and Summary: a pending lead question
        // stays the lead's through a switch between them, and only a lane that
        // leaves lead management falls back to the user. A question for the user stays
        // the user's wherever the lane goes.
        if matches!(route.responder, QuestionResponder::Lead { .. }) && !new.policy.is_managed() {
            route.responder = QuestionResponder::User;
            route.routing_revision = bump(route.routing_revision)?;
        } else if moves_to_new_lead && let Some(lead) = &new.lead_thread_id {
            route.responder = QuestionResponder::Lead {
                thread_id: lead.clone(),
            };
            route.routing_revision = bump(route.routing_revision)?;
        }
        route.management_revision = new.management_revision;
        q.responder = Some(route.responder.clone());
        q.routing_revision = route.routing_revision;
        q.management_revision = Some(route.management_revision);
        if moves_to_new_lead {
            // The new lead lists it in its first page slot, which must hold it.
            if crate::repo::lane_delivery::question_page_first_slot_bytes(&q)?
                > LANE_QUESTIONS_PAGE_BYTES - 1024
            {
                return Err(err(LaneManagementError::QuestionExceedsPageBytes));
            }
            moved.push(MovedQuestion {
                question_id: question_id.clone(),
                group_id: q.group_id.clone(),
                group_index: q.group_index,
                routing_revision: route.routing_revision,
            });
        }
        let responder = match &route.responder {
            QuestionResponder::Lead { thread_id } => Some(thread_id.as_str()),
            _ => None,
        };
        c.execute("UPDATE lane_question_routes SET responder_thread_id=?2,management_revision=?3,routing_revision=?4,payload=?5 WHERE question_id=?1",params![route_id,responder,route.management_revision,route.routing_revision,json(&route)?])?;
        c.execute(
            "UPDATE user_questions SET payload=?2 WHERE id=?1",
            params![question_id, json(&q)?],
        )?;
    }
    Ok(moved)
}
fn bump(revision: u64) -> Result<u64, StorageError> {
    revision
        .checked_add(1)
        .ok_or(StorageError::OutOfRange("routing revision"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Restamp,
    Retire,
}
/// What happens to a pending notice when the relation changes. Decided from the row's
/// columns alone, so a payload that no longer decodes cannot block a retirement.
fn retain(event_kind: &str, destination: &str, new: &LaneRecord, same_lead: bool) -> Fate {
    let to_lane = destination == new.thread_id;
    let to_lead = new.lead_thread_id.as_deref() == Some(destination);
    match event_kind {
        // Accepted answers, and instructions the lane already received, outlive the lead
        // relation. The change withdrew the unreceived instructions before this.
        "answer" | "instruction" if to_lane => Fate::Restamp,
        "nudge" if same_lead && to_lane => Fate::Restamp,
        "question"
        | "ready"
        | "failed"
        | "closed"
        | "user_answered"
        | "intervention"
        | "handover"
        | crate::lane_delivery::INSTRUCTIONS_WITHDRAWN
            if same_lead && to_lead =>
        {
            Fate::Restamp
        }
        "milestone" if same_lead && new.policy == LanePolicy::Attached && to_lead => Fate::Restamp,
        _ => Fate::Retire,
    }
}

type NoticeRow = (String, String, String, Option<String>);

pub(super) fn notifications(
    c: &Connection,
    old: &LaneRecord,
    new: &LaneRecord,
    strict: bool,
) -> Result<(), StorageError> {
    // Tombstoned destinations are already fenced and must not be updated. An unreceived
    // instruction belongs to the lane of its ledger entry: the change of that lane withdrew it
    // before this, and one still pending is the fence's or another lane's.
    let mut s=c.prepare("SELECT notification_id,destination_thread_id,event_kind,receipt_prompt_id FROM lane_notifications WHERE source_kind='lane' AND lane_id=?1 AND state='pending' AND ((source_kind='lane' AND event_kind IN ('answer','instruction')) OR source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND (receipt_prompt_id IS NOT NULL OR NOT EXISTS(SELECT 1 FROM lane_instructions i WHERE i.notification_id=lane_notifications.notification_id))")?;
    let notices = s
        .query_map([&old.lane_id], |r| {
            Ok::<NoticeRow, _>((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<Vec<_>, _>>();
    // These columns decide what happens to a row, so one that does not decode refuses every
    // operation, whether the row would have been restamped or retired.
    let notices = strict_read(notices.map_err(Into::into))?;
    let same_lead = old.policy.is_managed()
        && new.policy.is_managed()
        && old.lead_thread_id == new.lead_thread_id;
    for (notification_id, destination, event_kind, receipt) in notices {
        // Release the entire touched batch so unrelated lanes are immediately
        // retryable. Ownership, destination epoch and Stop are unchanged.
        c.execute("UPDATE lane_delivery_destinations SET claim_epoch=claim_epoch+1,lease_token=NULL,lease_until_ns=NULL WHERE thread_id=?1 AND lease_token IS NOT NULL",[&destination])?;
        // The batch holds notices of other lanes too; those of a deleted lane are fenced.
        c.execute("UPDATE lane_notifications SET claim_epoch=NULL WHERE destination_thread_id=?1 AND state='pending' AND ((source_kind='lane' AND event_kind IN ('answer','instruction')) OR source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND NOT EXISTS(SELECT 1 FROM lanes x WHERE x.lane_id=lane_notifications.lane_id AND x.thread_id IN (SELECT thread_id FROM thread_tombstones))",[&destination])?;
        // A receipt the host committed is the lead's, not the notice's: a notice that
        // points at one must be provably received, else this operation cannot know
        // whether the lead already saw it.
        if strict && receipt.is_some() && !receipt_proved(c, &notification_id)? {
            return Err(unreadable());
        }
        match retain(&event_kind, &destination, new, same_lead) {
            Fate::Restamp => {
                let payload = carried_payload(c, &notification_id, new.management_revision)?;
                // Same notification ID, semantic key and receipt; never duplicate input.
                c.execute("UPDATE lane_notifications SET management_revision=?2,payload=?3 WHERE notification_id=?1",params![notification_id,new.management_revision,payload])?;
            }
            Fate::Retire => {
                // A received notice is settled, not dropped; Detach and SetPolicy keep
                // retiring it as before.
                let state = if strict && receipt.is_some() {
                    "acked"
                } else {
                    "obsolete"
                };
                c.execute(
                    "UPDATE lane_notifications SET state=?2 WHERE notification_id=?1",
                    params![notification_id, state],
                )?;
            }
        }
    }
    Ok(())
}
/// The payload of a pending notice carried to `revision`. One this build cannot read or match
/// to its row, or that no longer fits once carried, refuses the whole operation.
fn carried_payload(
    c: &Connection,
    notification_id: &str,
    revision: u64,
) -> Result<String, StorageError> {
    let mut statement = c.prepare(&format!(
        "SELECT {LANE_ROW_COLUMNS},i.notification_id IS NOT NULL,i.lane_id,i.instruction_seq,t.thread_id
         FROM lane_notifications n
         LEFT JOIN lane_instructions i ON i.notification_id=n.notification_id
         LEFT JOIN lanes t ON t.lane_id=i.lane_id
         WHERE n.notification_id=?1"
    ))?;
    let mut rows = statement.query([notification_id])?;
    let row = rows.next()?.ok_or_else(unreadable)?;
    let columns = LaneRowColumns::read(row, 0)?;
    let ledger = LaneLedgerLink::read(row, 7)?;
    let Ok(mut notice) = read_lane_row(&columns, ledger.as_ref()) else {
        return Err(unreadable());
    };
    notice.management_revision = revision;
    let payload = json(&notice)?;
    // The size the outbox accepts.
    if payload.len() > 4096 {
        return Err(unreadable());
    }
    Ok(payload)
}
fn receipt_proved(c: &Connection, notification_id: &str) -> Result<bool, StorageError> {
    Ok(c.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM lane_notifications n JOIN host_input_receipts r ON r.prompt_id=n.receipt_prompt_id WHERE n.notification_id=?1 AND {})",
            crate::repo::lane_delivery::receipt_proof_sql(
                LaneNotification::RECEIPT_PREFIX,
                LaneNotification::PROVENANCE_KIND
            )
        ),
        [notification_id],
        |r| r.get(0),
    )?)
}
pub(super) fn episodes(
    c: &Connection,
    old: &LaneRecord,
    new: &LaneRecord,
    at: i64,
    strict: bool,
) -> Result<(), StorageError> {
    let mut s=c.prepare("SELECT episode_id,lane_id,payload FROM lane_stall_episodes WHERE lane_id=?1 AND management_revision=?2")?;
    let rows = s
        .query_map(params![old.lane_id, old.management_revision], |r| {
            Ok::<_, rusqlite::Error>((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>();
    let rows = if strict {
        strict_read(rows.map_err(Into::into))?
    } else {
        rows?
    };
    let same_lead = old.policy.is_managed()
        && new.policy.is_managed()
        && old.lead_thread_id == new.lead_thread_id;
    for (episode_id, lane_id, payload) in rows {
        let mut e: LaneStallEpisode = if strict {
            strict_read(parse(&payload))?
        } else {
            parse(&payload)?
        };
        if e.resolved_at_ns.is_some() {
            continue;
        }
        if strict && (e.episode_id != episode_id || e.lane_id != lane_id) {
            return Err(unreadable());
        }
        e.revision += 1;
        if same_lead {
            e.management_revision = new.management_revision;
        } else {
            e.resolved_at_ns = Some(at);
            if e.nudge_state == LaneNudgeState::Pending {
                e.nudge_state = LaneNudgeState::Obsolete;
            }
        }
        c.execute(
            "UPDATE lane_stall_episodes SET management_revision=?2,payload=?3 WHERE episode_id=?1",
            params![episode_id, e.management_revision, json(&e)?],
        )?;
    }
    Ok(())
}

/// Tells the new lead of every question that became its to answer, then, once, of the lane's
/// latest report as it was at hand-over.
pub(super) fn announce(
    c: &Connection,
    new: &LaneRecord,
    moved: &[MovedQuestion],
    at: i64,
) -> Result<(), StorageError> {
    let Some(lead) = new.lead_thread_id.as_deref() else {
        return Ok(());
    };
    let notice = |kind| LaneNotification {
        notification_id: String::new(),
        lane_id: new.lane_id.clone(),
        management_revision: new.management_revision,
        source_thread_id: new.thread_id.clone(),
        destination_thread_id: lead.to_owned(),
        kind,
        report_seq: None,
        created_at_ns: at,
    };
    // One notice per group and routing revision, in the order the groups were read.
    type Members<'a> = Vec<(&'a str, u32)>;
    let mut groups: Vec<((&str, u64), Members<'_>)> = Vec::new();
    for question in moved {
        let group = (question.group_id.as_str(), question.routing_revision);
        let member = (question.question_id.as_str(), question.group_index);
        match groups.iter_mut().find(|(key, _)| *key == group) {
            Some((_, members)) => members.push(member),
            None => groups.push((group, vec![member])),
        }
    }
    for ((_, routing_revision), members) in groups {
        crate::repo::lane_delivery::enqueue_question_group(
            c,
            &notice(LaneNotificationKind::Question {
                question_id: String::new(),
                routing_revision,
            }),
            &members,
        )?;
    }
    if new.latest_report_seq == 0 {
        return Ok(());
    }
    // The physical latest report, not the one a reader of the present state would show:
    // a reference that points at nothing, or at a row that cannot be read, is damage.
    let report = match crate::repo::lanes::latest_report(c, new) {
        Ok(Some(report)) => report,
        Ok(None) => return Err(unreadable()),
        Err(e) => return Err(strict_error(e)),
    };
    if crate::repo::lanes::dismissed_resume_report(c, &report)? {
        return Ok(());
    }
    let budget = handover_budget(&notice(LaneNotificationKind::Handover {
        report_seq: u64::MAX,
        status: report.status,
        needs_human: true,
        summary: String::new(),
    }))?;
    crate::repo::lane_delivery::enqueue(
        c,
        notice(LaneNotificationKind::Handover {
            report_seq: report.report_seq,
            status: report.status,
            needs_human: report.needs_human,
            summary: bounded_handover_summary(&report.summary, budget),
        }),
    )?;
    Ok(())
}

/// Bytes of escaped summary a hand-over may carry so that its payload, at the widest ID,
/// revision and timestamp it can ever be restamped with, stays within the outbox limit.
/// Three bytes stay free for the ellipsis of a cut summary.
fn handover_budget(skeleton: &LaneNotification) -> Result<usize, StorageError> {
    let mut worst = skeleton.clone();
    worst.notification_id = format!("ln-{}", "f".repeat(64));
    worst.management_revision = u64::MAX;
    worst.created_at_ns = i64::MIN;
    4096usize
        .checked_sub(json(&worst)?.len() + "…".len())
        .ok_or(StorageError::LaneDeliveryConflict("notification_too_large"))
}

/// The longest prefix of `summary` that is at most 512 raw bytes, ends on a character
/// boundary and whose JSON-escaped form is at most `budget` bytes; `…` marks a cut.
pub(super) fn bounded_handover_summary(summary: &str, budget: usize) -> String {
    let escaped = |s: &str| serde_json::to_string(s).map_or(usize::MAX, |j| j.len() - 2);
    if summary.len() <= 512 && escaped(summary) <= budget {
        return summary.to_owned();
    }
    let mut end = 0;
    for (i, ch) in summary.char_indices() {
        let next = i + ch.len_utf8();
        if next > 512 || escaped(&summary[..next]) > budget {
            break;
        }
        end = next;
    }
    format!("{}…", &summary[..end])
}
