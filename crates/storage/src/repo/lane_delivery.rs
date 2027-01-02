//! Transactional lane source writes. No runtime scheduling policy lives here.
use crate::question_refs::{AskExtras, QuestionRefOrigin, SupersedeRejection};
use crate::repo::question_refs;
use crate::{StorageError, lane_delivery::*};
use event_bus::{AnswerOrigin, UserQuestion};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

mod classify;
mod delivery;
mod guards;
mod issues;
mod question_groups;
mod recovery;
mod user_answers;
mod waiting;
pub(crate) use classify::{
    LANE_ROW_COLUMNS, LaneLedgerLink, LaneRowColumns, classify_lane_row, column, read_lane_row,
};
pub(crate) use delivery::*;
pub(crate) use guards::*;
pub(crate) use issues::record_issues;
pub(crate) use question_groups::unreceived_question_groups;
pub(crate) use recovery::*;
pub(crate) use user_answers::unreceived_user_answers;

fn transaction(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}
fn json(value: &impl Serialize) -> Result<String, StorageError> {
    serde_json::to_string(value).map_err(|e| StorageError::Serialization(e.to_string()))
}
fn parse<T: DeserializeOwned>(value: &str) -> Result<T, StorageError> {
    serde_json::from_str(value).map_err(|e| StorageError::Serialization(e.to_string()))
}
fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}
fn id(value: &str) -> Result<(), StorageError> {
    if value.is_empty() || value.len() > 256 {
        return Err(conflict("invalid_id"));
    }
    Ok(())
}
fn live_thread(conn: &Connection, thread: &str) -> Result<(), StorageError> {
    id(thread)?;
    let deleted: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?1)",
        [thread],
        |r| r.get(0),
    )?;
    if deleted {
        return Err(StorageError::Tombstoned {
            thread_id: Some(thread.into()),
            run_id: None,
        });
    }
    Ok(())
}
fn lane(conn: &Connection, lane_id: &str) -> Result<crate::lanes::LaneRecord, StorageError> {
    crate::repo::lanes::get(conn, lane_id)?.ok_or_else(|| StorageError::LaneNotFound {
        lane_id: lane_id.into(),
    })
}
/// [`lane`] reading only the columns a delivery needs, so that a lane whose row does not decode
/// can still be reported to its lead and does not fail the claim its notice is part of.
fn lane_header(
    conn: &Connection,
    lane_id: &str,
) -> Result<crate::repo::lanes::LaneHeader, StorageError> {
    crate::repo::lanes::header(conn, lane_id)?.ok_or_else(|| StorageError::LaneNotFound {
        lane_id: lane_id.into(),
    })
}
fn management(current: u64, expected: u64) -> Result<(), StorageError> {
    if current != expected {
        return Err(StorageError::StaleRevision {
            kind: "management",
            expected,
            current,
        });
    }
    Ok(())
}

/// Every event kind [`semantic`] writes. A stored row of any other kind is one this build does
/// not know.
const KNOWN_LANE_EVENT_KINDS: [&str; 12] = [
    "question",
    "answer",
    "user_answered",
    "ready",
    "failed",
    "closed",
    "nudge",
    "milestone",
    "intervention",
    "instruction",
    "handover",
    crate::lane_delivery::INSTRUCTIONS_WITHDRAWN,
];

/// Semantic identity is independent of report sequence, summary and delivery batch.
fn semantic(kind: &LaneNotificationKind) -> Result<(&'static str, String), StorageError> {
    Ok(match kind {
        LaneNotificationKind::Question {
            question_id,
            routing_revision,
        } => ("question", json(&(question_id, routing_revision))?),
        LaneNotificationKind::Answer {
            question_id,
            routing_revision,
        } => ("answer", json(&(question_id, routing_revision))?),
        LaneNotificationKind::UserAnswered {
            question_id,
            routing_revision,
        } => ("user_answered", json(&(question_id, routing_revision))?),
        LaneNotificationKind::Ready { revision, .. } => (
            "ready",
            revision
                .as_ref()
                .and_then(ArtifactRevision::fingerprint)
                .unwrap_or_else(|| "unknown".into()),
        ),
        LaneNotificationKind::Failed { episode, revision } => {
            id(episode)?;
            (
                "failed",
                json(&(
                    episode,
                    revision.as_ref().and_then(ArtifactRevision::fingerprint),
                ))?,
            )
        }
        LaneNotificationKind::Closed { close_id } => {
            id(close_id)?;
            ("closed", close_id.clone())
        }
        LaneNotificationKind::Nudge { episode_id } => {
            id(episode_id)?;
            ("nudge", episode_id.clone())
        }
        LaneNotificationKind::Milestone => ("milestone", "pending".into()),
        LaneNotificationKind::Intervention { input_id } => {
            id(input_id)?;
            ("intervention", input_id.clone())
        }
        LaneNotificationKind::Instruction { instruction_seq } => {
            ("instruction", instruction_seq.to_string())
        }
        // One per management relation: the revision is part of the key.
        LaneNotificationKind::Handover { .. } => ("handover", "relation".into()),
        // One per cause and change: two withdrawals are reported apart.
        LaneNotificationKind::InstructionsWithdrawn {
            cause,
            change_revision,
            ..
        } => (
            crate::lane_delivery::INSTRUCTIONS_WITHDRAWN,
            format!("{}:{change_revision}", cause.as_str()),
        ),
        _ => return Err(conflict("unsupported_notification")),
    })
}

/// Bytes the first slot of a `lane_questions` page takes for this question: the exact
/// measure of a question that must fit that slot (the page keeps 1 KiB of headroom). Used
/// where a question is created, where a page is assembled and where one is handed to a
/// new lead, so that all three agree.
pub(crate) fn question_page_first_slot_bytes(
    question: &UserQuestion,
) -> Result<usize, StorageError> {
    let projection = UserQuestion {
        recipient_run_ids: Vec::new(),
        ..question.clone()
    };
    Ok(json(&(Vec::<UserQuestion>::new(), &projection))?.len())
}

/// The semantic key and outbox row are one write. Returns the original stable ID
/// on a retry, even when that notification has already been ACKed.
pub(super) fn enqueue(conn: &Connection, notice: LaneNotification) -> Result<String, StorageError> {
    enqueue_keyed(conn, notice, None)
}

/// [`enqueue`] with `suffix` appended to the semantic key, for notices of one kind and key that
/// have to stay apart.
pub(crate) fn enqueue_keyed(
    conn: &Connection,
    mut notice: LaneNotification,
    suffix: Option<&str>,
) -> Result<String, StorageError> {
    live_thread(conn, &notice.source_thread_id)?;
    live_thread(conn, &notice.destination_thread_id)?;
    let current = lane(conn, &notice.lane_id)?;
    management(current.management_revision, notice.management_revision)?;
    let (event_kind, mut key) = semantic(&notice.kind)?;
    if let Some(suffix) = suffix {
        key = format!("{key}:{suffix}");
    }
    // A remote lead's notices are rows of the federation journal, written in this same
    // transaction, never outbox rows: the peer reads them and acknowledges nothing.
    if crate::repo::federation::peer_of_proxy(conn, &notice.destination_thread_id)?.is_some() {
        let id = format!(
            "ln-{:x}",
            Sha256::digest(
                json(&(
                    &notice.lane_id,
                    notice.management_revision,
                    event_kind,
                    if matches!(notice.kind, LaneNotificationKind::Milestone) {
                        format!("milestone:{}", notice.report_seq.unwrap_or(0))
                    } else {
                        key.clone()
                    }
                ))?
                .as_bytes()
            )
        );
        crate::repo::federation::journal_notice(conn, &notice, &current, event_kind, &id)?;
        return Ok(id);
    }
    if matches!(notice.kind, LaneNotificationKind::Milestone) {
        // Coalesce only work never claimed: an in-flight/received notice is an
        // immutable snapshot reference and must not be rewritten under a claimant.
        if let Some((rowid, original)) = unsent_milestone(conn, &notice)? {
            notice.notification_id = original.clone();
            conn.execute(
                "UPDATE lane_notifications SET payload=?2 WHERE rowid=?1",
                params![rowid, json(&notice)?],
            )?;
            return Ok(original);
        }
        // Sequence is only a grouping boundary for non-important milestones;
        // it never resets progress or creates a new ready/failed semantic event.
        key = format!("milestone:{}", notice.report_seq.unwrap_or(0));
    }
    if let Some(revision) = match &notice.kind {
        LaneNotificationKind::Ready { revision, .. }
        | LaneNotificationKind::Failed { revision, .. } => revision.as_ref(),
        _ => None,
    } && revision.fingerprint().is_none()
    {
        return Err(conflict("invalid_artifact_revision"));
    }
    insert_notice(conn, notice, event_kind, &key)
}

/// The row and ID of the milestone a further one of the same lane and destination is merged
/// into: never claimed or received, its receipt ID free, and one this build reads. Any other is
/// left as it is, as it may not be delivered.
fn unsent_milestone(
    conn: &Connection,
    notice: &LaneNotification,
) -> Result<Option<(i64, String)>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT n.rowid,{LANE_ROW_COLUMNS} FROM lane_notifications n
         WHERE n.lane_id=?1 AND n.management_revision=?2 AND n.destination_thread_id=?3 AND n.event_kind='milestone' AND n.state='pending' AND n.claim_epoch IS NULL AND n.receipt_prompt_id IS NULL
           AND NOT EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='{prefix}'||n.notification_id)
         ORDER BY n.rowid",
        prefix = LaneNotification::RECEIPT_PREFIX,
    ))?;
    let mut rows = statement.query(params![
        notice.lane_id,
        notice.management_revision,
        notice.destination_thread_id
    ])?;
    while let Some(row) = rows.next()? {
        if let Ok(original) = read_lane_row(&LaneRowColumns::read(row, 1)?, None) {
            return Ok(Some((row.get(0)?, original.notification_id)));
        }
    }
    Ok(None)
}

/// [`enqueue`] in a transaction of its own, for tests of a notice that no product path makes.
#[cfg(feature = "test-support")]
pub(crate) fn enqueue_for_test(
    conn: &Connection,
    notice: LaneNotification,
) -> Result<String, StorageError> {
    let tx = transaction(conn)?;
    let id = enqueue(&tx, notice)?;
    tx.commit()?;
    Ok(id)
}

/// The dedupe key and the outbox row of a local lead's notice; the original ID on a retry.
fn insert_notice(
    conn: &Connection,
    mut notice: LaneNotification,
    event_kind: &str,
    key: &str,
) -> Result<String, StorageError> {
    let original: Option<String> = conn.query_row(
        "SELECT notification_id FROM lane_notifications WHERE source_kind='lane' AND source_key=?1 AND management_revision=?2 AND event_kind=?3 AND semantic_key=?4",
        params![notice.lane_id, notice.management_revision, event_kind, key], |r| r.get(0)).optional()?;
    if let Some(original) = original {
        return Ok(original);
    }
    notice.notification_id = format!(
        "ln-{:x}",
        Sha256::digest(
            json(&(
                &notice.lane_id,
                notice.management_revision,
                event_kind,
                &key
            ))?
            .as_bytes()
        )
    );
    let payload = json(&notice)?;
    if payload.len() > 4096 {
        return Err(conflict("notification_too_large"));
    }
    crate::entity::SecretGuard::from_env().check_text("lane_notification", "payload", &payload)?;
    conn.execute("INSERT OR IGNORE INTO lane_delivery_keys(lane_id,management_revision,event_kind,dedupe_key,ledger_revision,created_at_ns) VALUES (?1,?2,?3,?4,0,?5)", params![notice.lane_id, notice.management_revision, event_kind, key, notice.created_at_ns])?;
    conn.execute("INSERT INTO lane_notifications(notification_id,lane_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![notice.notification_id,notice.lane_id,notice.management_revision,event_kind,key,notice.source_thread_id,notice.destination_thread_id,payload])?;
    Ok(notice.notification_id)
}

/// The failure episode of the notice about an unstarted lane whose row does not decode. The
/// notice has no report, so this is what tells the lead why the lane failed.
const UNREADABLE_LANE_EPISODE: &str = "lane_record_unreadable_so_the_lane_was_not_started";

/// Tells the lead of every unstarted lane whose row does not decode. Each lane is written on its
/// own, so that one that cannot be told does not stop the others. Returns the local leads told.
pub(crate) fn notify_unreadable_unstarted(
    conn: &Connection,
    excluded_runs: &std::collections::BTreeSet<String>,
    at_ns: i64,
) -> Result<Vec<String>, StorageError> {
    let mut leads = std::collections::BTreeSet::new();
    for lane in crate::repo::lanes::unreadable_unstarted(conn, excluded_runs)? {
        match notify_unreadable(conn, &lane, at_ns) {
            Ok(true) => {
                leads.insert(lane.lead_thread_id);
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(
                lane_id = %lane.lane_id,
                %error,
                "the lead of an unreadable lane could not be told"
            ),
        }
    }
    Ok(leads.into_iter().collect())
}

/// True when a local lead has the notice and should be woken.
fn notify_unreadable(
    conn: &Connection,
    lane: &crate::repo::lanes::UnreadableUnstarted,
    at_ns: i64,
) -> Result<bool, StorageError> {
    let tx = transaction(conn)?;
    if crate::repo::federation::peer_of_proxy(&tx, &lane.lead_thread_id)?.is_some() {
        crate::repo::federation::start_failed(
            &tx,
            &lane.lane_id,
            UNREADABLE_LANE_EPISODE,
            true,
            at_ns,
        )?;
        tx.commit()?;
        return Ok(false);
    }
    live_thread(&tx, &lane.thread_id)?;
    live_thread(&tx, &lane.lead_thread_id)?;
    let kind = LaneNotificationKind::Failed {
        episode: UNREADABLE_LANE_EPISODE.into(),
        revision: None,
    };
    let (event_kind, key) = semantic(&kind)?;
    insert_notice(
        &tx,
        LaneNotification {
            notification_id: String::new(),
            lane_id: lane.lane_id.clone(),
            management_revision: lane.management_revision,
            source_thread_id: lane.thread_id.clone(),
            destination_thread_id: lane.lead_thread_id.clone(),
            kind,
            report_seq: None,
            created_at_ns: at_ns,
        },
        event_kind,
        &key,
    )?;
    tx.commit()?;
    Ok(true)
}

/// Queues the question notices of one group at one routing revision. `template` is such a
/// notice; `members` are the group's `(question ID, group index)` pairs. A local lead gets
/// one notice, naming the member with the lowest index; the journal of a remote lead keeps
/// one row per member.
pub(super) fn enqueue_question_group(
    conn: &Connection,
    template: &LaneNotification,
    members: &[(&str, u32)],
) -> Result<(), StorageError> {
    let LaneNotificationKind::Question {
        routing_revision, ..
    } = template.kind
    else {
        return Err(conflict("unsupported_notification"));
    };
    let remote =
        crate::repo::federation::peer_of_proxy(conn, &template.destination_thread_id)?.is_some();
    let first = members.iter().min_by_key(|(_, index)| *index);
    let named = if remote {
        members
    } else {
        first.map_or(&[][..], std::slice::from_ref)
    };
    for (question_id, _) in named {
        let mut notice = template.clone();
        notice.kind = LaneNotificationKind::Question {
            question_id: (*question_id).into(),
            routing_revision,
        };
        enqueue(conn, notice)?;
    }
    Ok(())
}

/// Within the transaction that stores a user's answer to a question the lead routed to
/// the user, queues one body-less reference for the lane's current lead.
///
/// Only an explicit `RouteToUser` operation qualifies; a question that merely fell back
/// to the user (unbound delivery, detach) was never the lead's to hand over. A detached
/// lane and a lead whose thread is gone have no such notice. The lead is never made a
/// recipient of the question.
pub(crate) fn notify_lead_of_user_answer(
    conn: &Connection,
    route: &QuestionRouting,
    at_ns: i64,
) -> Result<Option<String>, StorageError> {
    let operation: Option<String> = conn.query_row(
        "SELECT operation_json FROM lane_question_routes WHERE question_id=?1",
        [&route.question_id],
        |r| r.get(0),
    )?;
    let routed_to_user = operation
        .as_deref()
        .map(parse::<(String, u64, u64, LaneQuestionAction)>)
        .transpose()?
        .is_some_and(|(.., action)| matches!(action, LaneQuestionAction::RouteToUser { .. }));
    if !routed_to_user {
        return Ok(None);
    }
    let current = lane(conn, &route.lane_id)?;
    let Some(lead) = current
        .lead_thread_id
        .as_deref()
        .filter(|_| current.policy.is_managed())
    else {
        return Ok(None);
    };
    let lead_deleted: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?1)",
        [lead],
        |r| r.get(0),
    )?;
    if lead_deleted {
        return Ok(None);
    }
    enqueue(
        conn,
        LaneNotification {
            notification_id: String::new(),
            lane_id: route.lane_id.clone(),
            management_revision: current.management_revision,
            source_thread_id: route.requester.thread_id.clone(),
            destination_thread_id: lead.into(),
            kind: LaneNotificationKind::UserAnswered {
                question_id: route.question_id.clone(),
                routing_revision: route.routing_revision,
            },
            report_seq: None,
            created_at_ns: at_ns,
        },
    )
    .map(Some)
}

pub(crate) fn routing(
    conn: &Connection,
    question_id: &str,
) -> Result<Option<QuestionRouting>, StorageError> {
    let payload: Option<String> = conn.prepare_cached("SELECT r.payload FROM lane_question_routes r WHERE question_id=?1 AND requester_run_id NOT IN (SELECT run_id FROM run_tombstones) AND requester_root_run_id NOT IN (SELECT run_id FROM run_tombstones) AND requester_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND (responder_thread_id IS NULL OR responder_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) OR EXISTS(SELECT 1 FROM user_questions q WHERE q.id=r.question_id AND q.answered=1)) AND EXISTS(SELECT 1 FROM lanes l WHERE l.lane_id=r.lane_id AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones))")?.query_row([question_id], |r| r.get(0)).optional()?;
    payload.as_deref().map(parse).transpose()
}
/// The hand-over of a question to the user, as the route's last operation records it. `None`
/// when there is no route or operation, the operation is not `RouteToUser`, or it does not
/// decode: none of those proves a hand-over.
pub(crate) fn forwarding(
    conn: &Connection,
    question_id: &str,
) -> Result<Option<LaneQuestionForwarding>, StorageError> {
    let operation: Option<String> = conn
        .prepare_cached("SELECT operation_json FROM lane_question_routes WHERE question_id=?1")?
        .query_row([question_id], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(operation
        .as_deref()
        .and_then(|operation| parse::<(String, u64, u64, LaneQuestionAction)>(operation).ok())
        .and_then(
            |(lead_thread_id, management_revision, routing_revision_before, action)| {
                matches!(action, LaneQuestionAction::RouteToUser { .. }).then_some(
                    LaneQuestionForwarding {
                        lead_thread_id,
                        management_revision,
                        routing_revision_before,
                    },
                )
            },
        ))
}
fn project(question: &mut UserQuestion, route: &QuestionRouting) {
    question.responder = Some(route.responder.clone());
    question.routing_revision = route.routing_revision;
    question.management_revision = Some(route.management_revision);
}
fn save_projection(conn: &Connection, question: &UserQuestion) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE user_questions SET payload=?2 WHERE id=?1",
        params![question.id, json(question)?],
    )?;
    Ok(())
}
fn responder_thread(responder: &QuestionResponder) -> Result<Option<&str>, StorageError> {
    match responder {
        QuestionResponder::User => Ok(None),
        QuestionResponder::Lead { thread_id } => Ok(Some(thread_id)),
        _ => Err(conflict("unsupported_responder")),
    }
}

pub(crate) fn create_questions(
    conn: &Connection,
    lane_id: &str,
    mut questions: Vec<UserQuestion>,
    requester: QuestionRequester,
    binding: LaneDeliveryBinding,
    at_ns: i64,
    extras: Option<&AskExtras>,
) -> Result<LaneQuestionCreated<Vec<UserQuestion>>, StorageError> {
    use crate::repo::user_questions;

    let tx = transaction(conn)?;
    let current = lane(&tx, lane_id)?;
    if questions.is_empty() || requester.thread_id != current.thread_id {
        return Err(conflict("requester_mismatch"));
    }
    if let Some(extras) = extras {
        // A lane-routed group is never replaced: its delivery is owned by the lane.
        if extras.supersedes.is_some() {
            return Err(StorageError::Supersede(SupersedeRejection::LaneRouted));
        }
        if extras.caller_run != requester.run_id || extras.asking_thread != requester.thread_id {
            return Err(conflict("requester_mismatch"));
        }
        question_refs::check_wake(extras)?;
    }
    user_questions::validate_group(&questions)?;
    let mut ids = std::collections::HashSet::with_capacity(questions.len());
    let mut payloads = Vec::with_capacity(questions.len());
    for question in &mut questions {
        if requester.run_id != question.run_id || requester.root_run_id != question.root_run_id {
            return Err(conflict("requester_mismatch"));
        }
        if !ids.insert(question.id.clone()) {
            return Err(conflict("question_id_reused"));
        }
        // An exact replay of an existing question is idempotent and consumes no quota.
        if let Some(old) = user_questions::get(&tx, &question.id)? {
            let route =
                routing(&tx, &question.id)?.ok_or_else(|| conflict("question_id_reused"))?;
            if route.lane_id != lane_id
                || route.requester != requester
                || old.group_id != question.group_id
                || old.group_title != question.group_title
                || old.heading != question.heading
                || old.body != question.body
                || old.options != question.options
                || old.blocking != question.blocking
            {
                return Err(conflict("question_id_reused"));
            }
            *question = old;
            payloads.push(None);
        } else {
            question.responder = None;
            question.routing_revision = 0;
            question.management_revision = None;
            payloads.push(Some(user_questions::prepare(question)?));
        }
    }
    let new_group = payloads.first().is_some_and(Option::is_some);
    let named = extras.map_or(&[][..], |extras| &extras.refs);
    let mut refs = Vec::new();
    if !new_group {
        let stored = question_refs::group_refs(&tx, &questions[0].group_id)?;
        // What woke the conversation is the first creation's observation, so a replay is
        // compared by what it names; whether a named ref had also woken it may differ.
        let explicit = stored
            .refs
            .iter()
            .filter(|stored| stored.origin != QuestionRefOrigin::Wake);
        if stored.skipped != 0
            || stored.beyond
            || explicit.clone().count() != named.len()
            || !named
                .iter()
                .zip(explicit)
                .all(|((named, _), stored)| question_refs::names_same(named, &stored.target))
        {
            return Err(conflict("question_id_reused"));
        }
    } else if let Some(extras) = extras {
        refs = question_refs::check(&tx, &extras.asking_thread, named)?;
    }
    match user_questions::check_capacity(&tx, &requester.run_id, payloads.iter().flatten().count())
    {
        Ok(()) => (),
        Err(StorageError::QuestionCapacity(capacity)) => {
            let previous: Option<String> = tx.query_row(
                "SELECT question_capacity_blocked_json FROM lanes WHERE lane_id=?1",
                [lane_id],
                |r| r.get(0),
            )?;
            let mut diagnostic = previous
                .as_deref()
                .map(parse::<QuestionCapacityBlocked>)
                .transpose()?
                .unwrap_or(QuestionCapacityBlocked {
                    requester_run_id: requester.run_id.clone(),
                    capacity,
                    attempts: 0,
                    first_at_ns: at_ns,
                    last_at_ns: at_ns,
                });
            diagnostic.requester_run_id = requester.run_id.clone();
            diagnostic.capacity = capacity;
            diagnostic.attempts = diagnostic.attempts.saturating_add(1);
            diagnostic.last_at_ns = at_ns;
            tx.execute(
                "UPDATE lanes SET question_capacity_blocked_json=?2 WHERE lane_id=?1",
                params![lane_id, json(&diagnostic)?],
            )?;
            tx.commit()?;
            return Ok(LaneQuestionCreated::CapacityBlocked(diagnostic));
        }
        Err(error) => return Err(error),
    }
    let lead = crate::repo::federation::answering_lead(&tx, &current)?;
    let responder = binding.responder(current.policy, lead.as_deref());
    let mut created = Vec::with_capacity(questions.len());
    for (question, payload) in questions.iter_mut().zip(payloads) {
        if let Some(payload) = payload {
            user_questions::insert(&tx, question, &payload)?;
            insert_question_route(&tx, &current, question, &requester, &responder)?;
            created.push((question.id.clone(), question.group_index));
        }
    }
    question_refs::insert(&tx, &questions[0].id, &refs)?;
    if new_group && let Some(wake) = extras.and_then(|extras| extras.wake.as_ref()) {
        question_refs::insert_wake(&tx, &questions[0].id, refs.len(), wake)?;
    }
    if let QuestionResponder::Lead { thread_id } = &responder
        && !created.is_empty()
    {
        let members: Vec<_> = created
            .iter()
            .map(|(question_id, index)| (question_id.as_str(), *index))
            .collect();
        enqueue_question_group(
            &tx,
            &LaneNotification {
                notification_id: String::new(),
                lane_id: current.lane_id.clone(),
                management_revision: current.management_revision,
                source_thread_id: current.thread_id.clone(),
                destination_thread_id: thread_id.clone(),
                kind: LaneNotificationKind::Question {
                    question_id: String::new(),
                    routing_revision: 1,
                },
                report_seq: None,
                created_at_ns: at_ns,
            },
            &members,
        )?;
    }
    tx.commit()?;
    Ok(LaneQuestionCreated::Created(questions))
}

fn insert_question_route(
    conn: &Connection,
    current: &crate::lanes::LaneRecord,
    question: &mut UserQuestion,
    requester: &QuestionRequester,
    responder: &QuestionResponder,
) -> Result<(), StorageError> {
    let lane_id = &current.lane_id;
    let route = QuestionRouting {
        question_id: question.id.clone(),
        lane_id: lane_id.clone(),
        requester: requester.clone(),
        responder: responder.clone(),
        management_revision: current.management_revision,
        routing_revision: 1,
        routed_by_lead: false,
        lead_note: None,
    };
    conn.execute("INSERT INTO lane_question_routes(question_id,lane_id,requester_run_id,requester_root_run_id,requester_thread_id,responder_thread_id,management_revision,routing_revision,payload) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![route.question_id,lane_id,route.requester.run_id,route.requester.root_run_id,route.requester.thread_id,responder_thread(&route.responder)?,route.management_revision,route.routing_revision,json(&route)?])?;
    project(question, &route);
    // Raw UTF-8 limits do not bound JSON escaping. A successfully created
    // question must fit the first slot of a lane_questions page; rejecting here
    // rolls back the question and route before an outbox notice can be queued.
    if question_page_first_slot_bytes(question)? > LANE_QUESTIONS_PAGE_BYTES - 1024 {
        return Err(conflict("question_exceeds_page_bytes"));
    }
    save_projection(conn, question)?;
    Ok(())
}

/// The lead's group decision: answer every member or hand the whole group to the user.
///
/// One `BEGIN IMMEDIATE` covers every member, so any member that is stale, answered,
/// cancelled, missing or not answerable by this lead leaves all of them untouched.
/// Each member keeps its own receipt (operation ID and normalized action); a retry of
/// the same operation returns the stored members, and the same ID with other content is
/// refused.
pub(crate) fn mutate_group(
    conn: &Connection,
    request: LaneGroupMutation,
) -> Result<Vec<UserQuestion>, StorageError> {
    let tx = transaction(conn)?;
    let mutated = mutate_group_in(&tx, request)?;
    tx.commit()?;
    Ok(mutated)
}

/// [`mutate_group`] inside a transaction the caller owns and commits, so a federation operation
/// receipt is written in the same commit as the answer.
pub(crate) fn mutate_group_in(
    tx: &Connection,
    request: LaneGroupMutation,
) -> Result<Vec<UserQuestion>, StorageError> {
    id(&request.operation_id)?;
    let actions = match &request.action {
        LaneGroupAction::RouteToUser { note } => {
            if let Some(note) = note {
                if note.trim().is_empty() || note.len() > MAX_LEAD_NOTE_BYTES {
                    return Err(StorageError::Serialization(
                        "lead note must be 1..2048 bytes".into(),
                    ));
                }
                crate::entity::SecretGuard::from_env().check_text(
                    "user_question",
                    "lead_note",
                    note,
                )?;
            }
            None
        }
        LaneGroupAction::Answer { answers, origin } => Some((answers, origin)),
    };
    let members = crate::repo::user_questions::group_members(tx, &request.group_id)?
        .ok_or_else(|| conflict("unknown_group"))?;
    let mut texts = std::collections::HashMap::new();
    if let Some((answers, _)) = actions {
        for (question_id, text) in answers {
            if texts.insert(question_id.as_str(), text).is_some() {
                return Err(conflict("duplicate_answer"));
            }
        }
        if texts.len() != members.len()
            || members.iter().any(|m| !texts.contains_key(m.id.as_str()))
        {
            return Err(conflict("answers_do_not_match_group"));
        }
    }
    let mut mutated = Vec::with_capacity(members.len());
    for member in members {
        let action = match (&request.action, texts.get(member.id.as_str())) {
            (LaneGroupAction::RouteToUser { note }, _) => {
                LaneQuestionAction::RouteToUser { note: note.clone() }
            }
            (LaneGroupAction::Answer { origin, .. }, Some(text)) => LaneQuestionAction::Answer {
                text: (*text).clone(),
                origin: origin.clone(),
            },
            _ => return Err(conflict("answers_do_not_match_group")),
        };
        mutated.push(mutate_member(
            tx,
            LaneQuestionMutation {
                lane_id: request.lane_id.clone(),
                question_id: member.id,
                lead_thread_id: request.lead_thread_id.clone(),
                expected_management_revision: request.expected_management_revision,
                expected_routing_revision: request.expected_routing_revision,
                operation_id: request.operation_id.clone(),
                action,
                at_ns: request.at_ns,
            },
        )?);
    }
    Ok(mutated)
}

fn mutate_member(
    tx: &Connection,
    request: LaneQuestionMutation,
) -> Result<UserQuestion, StorageError> {
    let current = lane(tx, &request.lane_id)?;
    management(
        current.management_revision,
        request.expected_management_revision,
    )?;
    if current.lead_thread_id.as_deref() != Some(&request.lead_thread_id) {
        return Err(conflict("not_current_lead"));
    }
    let mut route =
        routing(tx, &request.question_id)?.ok_or_else(|| conflict("missing_routing"))?;
    if route.lane_id != request.lane_id {
        return Err(conflict("wrong_lane"));
    }
    management(route.management_revision, current.management_revision)?;
    let operation = json(&(
        &request.lead_thread_id,
        request.expected_management_revision,
        request.expected_routing_revision,
        &request.action,
    ))?;
    let (old_id, old_operation): (Option<String>, Option<String>) = tx.query_row(
        "SELECT operation_id,operation_json FROM lane_question_routes WHERE question_id=?1",
        [&request.question_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut question = crate::repo::user_questions::get(tx, &request.question_id)?
        .ok_or_else(|| conflict("unknown_question"))?;
    if question.cancelled {
        return Err(StorageError::QuestionCancelled);
    }
    if old_id.as_deref() == Some(&request.operation_id) {
        if old_operation.as_deref() != Some(&operation) {
            return Err(conflict("operation_id_reused"));
        }
        return Ok(question);
    }
    // An answer advances routing_revision too, but leaves the lead responder
    // unchanged. Classify a competing answer from the same listing as answered,
    // not as a route change. A User responder still takes the stale-routing path.
    if question.answer.is_some()
        && responder_thread(&route.responder)? == Some(&request.lead_thread_id)
    {
        return Err(StorageError::QuestionAlreadyAnswered);
    }
    if route.routing_revision != request.expected_routing_revision {
        return Err(StorageError::StaleRevision {
            kind: "routing",
            expected: request.expected_routing_revision,
            current: route.routing_revision,
        });
    }
    if responder_thread(&route.responder)? != Some(&request.lead_thread_id) {
        return Err(conflict("not_current_responder"));
    }
    if question.answer.is_some() {
        return Err(StorageError::QuestionAlreadyAnswered);
    }
    // Another question's notice may hold a payload that is not JSON: it is no match here.
    tx.execute("UPDATE lane_notifications SET state='obsolete' WHERE lane_id=?1 AND event_kind='question' AND CASE WHEN typeof(payload)='text' AND json_valid(payload) THEN json_extract(payload,'$.kind.question_id') END=?2 AND state='pending'", params![request.lane_id,request.question_id])?;
    route.routing_revision = route
        .routing_revision
        .checked_add(1)
        .ok_or(StorageError::OutOfRange("routing revision"))?;
    match &request.action {
        LaneQuestionAction::RouteToUser { note } => {
            route.responder = QuestionResponder::User;
            route.routed_by_lead = true;
            route.lead_note = note.clone();
        }
        LaneQuestionAction::Answer { text, origin } => {
            match origin {
                AnswerOrigin::LaneLead { run_id, thread_id }
                    if thread_id == &request.lead_thread_id =>
                {
                    id(run_id)?
                }
                _ => return Err(conflict("invalid_lane_answer_origin")),
            }
            crate::repo::user_questions::answer_member(tx, &mut question, text, origin)?;
            enqueue(
                tx,
                LaneNotification {
                    notification_id: String::new(),
                    lane_id: request.lane_id.clone(),
                    management_revision: route.management_revision,
                    source_thread_id: request.lead_thread_id.clone(),
                    destination_thread_id: route.requester.thread_id.clone(),
                    kind: LaneNotificationKind::Answer {
                        question_id: question.id.clone(),
                        routing_revision: route.routing_revision,
                    },
                    report_seq: None,
                    created_at_ns: request.at_ns,
                },
            )?;
        }
    }
    project(&mut question, &route);
    tx.execute("UPDATE lane_question_routes SET responder_thread_id=?2,routing_revision=?3,payload=?4,operation_id=?5,operation_json=?6 WHERE question_id=?1 AND routing_revision=?7", params![route.question_id,responder_thread(&route.responder)?,route.routing_revision,json(&route)?,request.operation_id,operation,request.expected_routing_revision])?;
    save_projection(tx, &question)?;
    Ok(question)
}

/// Snapshot-cutoff keyset pagination; every page checks current management and
/// rejects a cursor if its lead or management fingerprint changed.
pub(crate) fn questions(
    conn: &Connection,
    lead: &str,
    cursor: Option<LaneQuestionCursor>,
) -> Result<LaneQuestionPage, StorageError> {
    live_thread(conn, lead)?;
    let mut relations=conn.prepare("SELECT lane_id,management_revision FROM lanes WHERE lead_thread_id=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones) ORDER BY lane_id")?;
    let relations = relations
        .query_map([lead], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let fingerprint = format!("{:x}", Sha256::digest(json(&relations)?.as_bytes()));
    let cursor = match cursor {
        Some(cursor)
            if cursor.lead_thread_id == lead && cursor.management_fingerprint == fingerprint =>
        {
            cursor
        }
        Some(_) => return Err(conflict("stale_cursor")),
        None => LaneQuestionCursor {
            lead_thread_id: lead.into(),
            management_fingerprint: fingerprint,
            snapshot_max_rowid: conn.query_row(
                "SELECT COALESCE(MAX(rowid),0) FROM lane_question_routes",
                [],
                |r| r.get(0),
            )?,
            after_question_id: String::new(),
        },
    };
    use crate::repo::user_questions::NEW_FORMAT_Q;
    let first_page = cursor.after_question_id.is_empty();
    let mut statement=conn.prepare(&format!("SELECT r.question_id FROM lane_question_routes r JOIN lanes l ON l.lane_id=r.lane_id JOIN user_questions q ON q.id=r.question_id WHERE r.responder_thread_id=?1 AND l.lead_thread_id=?1 AND r.management_revision=l.management_revision AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND q.answered=0 AND q.cancelled=0 AND r.question_id>?2 AND r.rowid<=?3 AND {NEW_FORMAT_Q} ORDER BY r.question_id LIMIT 21"))?;
    let ids = statement
        .query_map(
            params![lead, cursor.after_question_id, cursor.snapshot_max_rowid],
            |r| r.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let mut page = LaneQuestionPage {
        questions: Vec::new(),
        next_cursor: None,
        has_more: false,
        unreadable_pending: if first_page {
            unreadable_pending(conn, lead)?
        } else {
            Vec::new()
        },
    };
    let scanned_all = ids.len() > LANE_DELIVERY_PAGE_MAX;
    let mut last_scanned: Option<String> = None;
    let mut whole_groups: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    for question_id in ids {
        let Some(mut question) = crate::repo::user_questions::get(conn, &question_id)? else {
            last_scanned = Some(question_id);
            continue;
        };
        // A question is listed only while its whole group can be read: a lead never
        // decides part of one `ask_user` call, and a damaged member hides the group, not
        // its neighbours. A storage failure is not damage and propagates.
        let whole = match whole_groups.get(&question.group_id) {
            Some(whole) => *whole,
            None => {
                let whole =
                    match crate::repo::user_questions::group_members(conn, &question.group_id) {
                        Ok(members) => members.is_some(),
                        Err(error) if error.is_data_decode_error() => false,
                        Err(error) => return Err(error),
                    };
                whole_groups.insert(question.group_id.clone(), whole);
                whole
            }
        };
        if !whole {
            last_scanned = Some(question_id);
            continue;
        }
        // Continuation links are not lead-inbox routing. Their growth across
        // restores must not change this bounded, responder-only projection.
        question.recipient_run_ids.clear();
        let bytes = json(&(&page.questions, &question))?.len();
        if page.questions.is_empty()
            && question_page_first_slot_bytes(&question)? > LANE_QUESTIONS_PAGE_BYTES - 1024
        {
            // Escaping may expand otherwise-valid UTF-8 source fields. Never
            // return an empty has_more page without a usable continuation.
            return Err(conflict("question_exceeds_page_bytes"));
        }
        if page.questions.len() >= LANE_DELIVERY_PAGE_MAX
            || bytes > LANE_QUESTIONS_PAGE_BYTES - 1024
        {
            page.has_more = true;
            break;
        }
        last_scanned = Some(question_id);
        page.questions.push(question);
    }
    // Rows that were skipped are scanned too: more may follow them even when this page holds
    // fewer than a page of questions, and the next page starts after the last row looked at.
    if scanned_all {
        page.has_more = true;
    }
    if page.has_more {
        page.next_cursor = last_scanned.map(|after_question_id| LaneQuestionCursor {
            after_question_id,
            ..cursor
        });
    }
    Ok(page)
}

pub(crate) fn append_report(
    conn: &Connection,
    lane_id: &str,
    expected_management_revision: u64,
    input: crate::lanes::LaneReportInput,
    at_ns: i64,
) -> Result<crate::lanes::LaneReportAppended, StorageError> {
    let tx = transaction(conn)?;
    let appended =
        append_report_in_transaction(&tx, lane_id, expected_management_revision, input, at_ns)?;
    tx.commit()?;
    Ok(appended)
}
/// [`append_report`] only while the lane's root run is `root_run_id` at
/// `expected_generation`; otherwise `None` with nothing written. The check and the
/// append share one transaction, so a restart in between cannot receive the report.
pub(crate) fn append_report_for_root(
    conn: &Connection,
    lane_id: &str,
    expected_management_revision: u64,
    expected_generation: u64,
    root_run_id: &str,
    input: crate::lanes::LaneReportInput,
    at_ns: i64,
) -> Result<Option<crate::lanes::LaneReportAppended>, StorageError> {
    let tx = transaction(conn)?;
    let current = lane(&tx, lane_id)?;
    if current.generation != expected_generation
        || current.root_run_id.as_deref() != Some(root_run_id)
    {
        return Ok(None);
    }
    let appended =
        append_report_in_transaction(&tx, lane_id, expected_management_revision, input, at_ns)?;
    tx.commit()?;
    Ok(Some(appended))
}
pub(crate) fn append_report_in_transaction(
    tx: &Transaction<'_>,
    lane_id: &str,
    expected_management_revision: u64,
    input: crate::lanes::LaneReportInput,
    at_ns: i64,
) -> Result<crate::lanes::LaneReportAppended, StorageError> {
    // A harness failure episode has one immutable Report, not one per retry.
    let current = lane(tx, lane_id)?;
    management(current.management_revision, expected_management_revision)?;
    if input.producer == event_bus::LaneReportProducer::Harness
        && input.status == event_bus::LaneStatus::Failed
        && let Some(episode) = &input.failure_episode
    {
        let seq: Option<u64> = tx.query_row(
            "SELECT report_seq FROM lane_reports WHERE lane_id=?1 AND management_revision=?2 AND failure_episode=?3 AND producer='harness' AND status='failed' ORDER BY report_seq LIMIT 1",
            params![lane_id, expected_management_revision, episode], |r| r.get(0),
        ).optional()?;
        if let Some(seq) = seq {
            let report = crate::repo::lanes::report_at(tx, lane_id, seq)?
                .ok_or_else(|| conflict("missing_failure_report"))?;
            return Ok(crate::lanes::LaneReportAppended {
                lane: current,
                report,
            });
        }
    }
    let appended = crate::repo::lanes::append_report_in_transaction(
        tx,
        lane_id,
        expected_management_revision,
        &input,
        at_ns,
    )?;
    // A new terminal artifact must unblock delivery even if runtime crashes
    // immediately after this source commit, before scheduling its outbox.
    let recovery_diagnostic = input.status == event_bus::LaneStatus::Failed
        && input.producer == event_bus::LaneReportProducer::Harness
        && matches!(
            input.reason_code.as_deref(),
            Some(
                "restore_failed"
                    | crate::lane_delivery::CHAT_RESUME_REQUIRED
                    | crate::lane_delivery::ACTIVATED_CLAIM_REQUIRES_CHAT_RESUME
                    | crate::lane_delivery::SETUP_REQUIRED
                    | crate::lane_delivery::CLOUD_RECOVERY_ATTENTION
            )
        );
    // Repairing a restore source is NOT a wake-guard reset signal. The diagnostic
    // Report must not manufacture terminal work progress for its outgoing guard.
    if !recovery_diagnostic
        && matches!(
            input.status,
            event_bus::LaneStatus::Ready | event_bus::LaneStatus::Failed
        )
    {
        let expected = guard(tx, lane_id)?.revision;
        guards::update_guard_in_transaction(
            tx,
            lane_id,
            expected,
            LaneGuardSignal::TerminalArtifact {
                revision: input.artifact_revision.clone(),
                failure_episode: input.failure_episode.clone(),
            },
        )?;
    }
    let current = &appended.lane;
    if let Some(destination) = &current.lead_thread_id {
        let kind = match input.status {
            event_bus::LaneStatus::Ready => Some(LaneNotificationKind::Ready {
                revision: input.artifact_revision.clone(),
                // The report's own bump (`report_progress`) is already applied.
                request_revision: crate::repo::lane_control::request_revision(tx, lane_id)?,
            }),
            event_bus::LaneStatus::Failed => Some(LaneNotificationKind::Failed {
                episode: input
                    .failure_episode
                    .clone()
                    .ok_or_else(|| conflict("missing_failure_episode"))?,
                revision: input.artifact_revision.clone(),
            }),
            // A waiting report that only points at questions the lead already has a
            // notice for queues none; the report itself is stored and listed.
            _ if current.policy == event_bus::LanePolicy::Attached
                && !(input.status == event_bus::LaneStatus::Waiting
                    && !input.question_refs.is_empty()
                    && input.artifact_refs.is_empty()
                    && input.artifact_revision.is_none()
                    && waiting::question_refs_notified(tx, current, &input.question_refs)?) =>
            {
                Some(LaneNotificationKind::Milestone)
            }
            _ => None,
        };
        if let Some(kind) = kind {
            enqueue(
                tx,
                LaneNotification {
                    notification_id: String::new(),
                    lane_id: lane_id.into(),
                    management_revision: current.management_revision,
                    source_thread_id: current.thread_id.clone(),
                    destination_thread_id: destination.clone(),
                    kind,
                    report_seq: Some(appended.report.report_seq),
                    created_at_ns: at_ns,
                },
            )?;
        }
    }
    Ok(appended)
}

/// Called inside the host receipt writer's transaction, including restores with
/// evidence and snapshots. Agent-authored input is never promoted to User here.
pub(crate) fn notify_user_input(
    conn: &Connection,
    receipt: &crate::HostInputReceipt,
) -> Result<(), StorageError> {
    if receipt.provenance != crate::HostInputProvenance::User {
        return Ok(());
    }
    let lane_id: Option<String> = conn.query_row(
        "SELECT lane_id FROM lanes WHERE root_run_id=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)",
        [&receipt.root_run_id], |r| r.get(0)).optional()?;
    // A real input is the reset signal, not a later best-effort runtime write.
    // Include the source lane itself and lanes currently managed by this root.
    let mut statement = conn.prepare("SELECT lane_id FROM lanes WHERE (root_run_id=?1 OR lead_thread_id=(SELECT json_extract(config_json,'$.thread_id') FROM run_contexts WHERE run_id=?1)) AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)")?;
    let affected = statement
        .query_map([&receipt.root_run_id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in affected {
        crate::repo::lane_control::input_progress(
            conn,
            &id,
            lane_id.as_ref() == Some(&id),
            true,
            receipt.accepted_at_ns,
        )?;
        let state = guards::guard(conn, &id)?;
        guards::update_guard_in_transaction(
            conn,
            &id,
            state.revision,
            LaneGuardSignal::RealUserInput,
        )?;
    }
    let Some(lane_id) = lane_id else {
        return Ok(());
    };
    let current = lane(conn, &lane_id)?;
    if let Some(destination) = current.lead_thread_id {
        enqueue(
            conn,
            LaneNotification {
                notification_id: String::new(),
                lane_id,
                management_revision: current.management_revision,
                source_thread_id: current.thread_id,
                destination_thread_id: destination,
                kind: LaneNotificationKind::Intervention {
                    input_id: receipt.prompt_id.clone(),
                },
                report_seq: None,
                created_at_ns: receipt.accepted_at_ns,
            },
        )?;
    }
    Ok(())
}

/// Receipt of actual lane input + reference-only intervention notification.
pub(crate) fn accept_input(
    conn: &Connection,
    lane_id: &str,
    receipt: crate::HostInputReceipt,
) -> Result<(), StorageError> {
    if receipt.provenance != crate::HostInputProvenance::User {
        return Err(conflict("not_user_input"));
    }
    let tx = transaction(conn)?;
    let current = lane(&tx, lane_id)?;
    if current.root_run_id.as_deref() != Some(&receipt.root_run_id) {
        return Err(conflict("input_lane_mismatch"));
    }
    let existing =
        crate::repo::host_input_receipt::for_ids(&tx, std::slice::from_ref(&receipt.prompt_id))?;
    if let Some(previous) = existing.first() {
        if previous.run_id != receipt.run_id
            || previous.text != receipt.text
            || previous.provenance != receipt.provenance
        {
            return Err(conflict("input_id_reused"));
        }
    } else {
        crate::repo::host_input_receipt::insert(&tx, &receipt)?;
    }
    if let Some(destination) = current.lead_thread_id {
        enqueue(
            &tx,
            LaneNotification {
                notification_id: String::new(),
                lane_id: lane_id.into(),
                management_revision: current.management_revision,
                source_thread_id: current.thread_id,
                destination_thread_id: destination,
                kind: LaneNotificationKind::Intervention {
                    input_id: receipt.prompt_id,
                },
                report_seq: None,
                created_at_ns: receipt.accepted_at_ns,
            },
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Pending questions of the lead's lanes that were stored before groups and can no
/// longer be read or answered, per lane. Terminal ones are not reported: nothing
/// waits on them.
fn unreadable_pending(
    conn: &Connection,
    lead: &str,
) -> Result<Vec<UnreadableLaneQuestions>, StorageError> {
    use crate::repo::user_questions::NEW_FORMAT_Q;
    let mut statement = conn.prepare(&format!(
        "SELECT r.lane_id, count(*) FROM lane_question_routes r JOIN lanes l ON l.lane_id=r.lane_id JOIN user_questions q ON q.id=r.question_id WHERE l.lead_thread_id=?1 AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND q.answered=0 AND q.cancelled=0 AND NOT ({NEW_FORMAT_Q}) GROUP BY r.lane_id ORDER BY r.lane_id"
    ))?;
    Ok(statement
        .query_map([lead], |r| {
            Ok(UnreadableLaneQuestions {
                lane_id: r.get(0)?,
                count: r.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

/// A lane's lead stops being able to answer (a remote lead's relationship ended): its
/// unanswered questions go to the user, where the core's own people can answer them. The
/// routing revision moves like any change of responder, so a stale answer is refused.
pub(crate) fn route_open_questions_to_user(
    conn: &Connection,
    lane_id: &str,
    lead_thread_id: &str,
) -> Result<(), StorageError> {
    let mut statement = conn.prepare(
        "SELECT r.question_id FROM lane_question_routes r JOIN user_questions q ON q.id=r.question_id WHERE r.lane_id=?1 AND r.responder_thread_id=?2 AND q.answered=0 AND q.cancelled=0",
    )?;
    let ids = statement
        .query_map(params![lane_id, lead_thread_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        let Some(mut route) = routing(conn, &id)? else {
            continue;
        };
        let Some(mut question) = crate::repo::user_questions::get(conn, &id)? else {
            continue;
        };
        route.routing_revision = route
            .routing_revision
            .checked_add(1)
            .ok_or(StorageError::OutOfRange("routing revision"))?;
        route.responder = QuestionResponder::User;
        project(&mut question, &route);
        conn.execute(
            "UPDATE lane_question_routes SET responder_thread_id=NULL,routing_revision=?2,payload=?3 WHERE question_id=?1",
            params![id, route.routing_revision, json(&route)?],
        )?;
        save_projection(conn, &question)?;
    }
    Ok(())
}
#[cfg(test)]
#[path = "lane_delivery/withdrawal_notice_tests.rs"]
mod withdrawal_notice_tests;
