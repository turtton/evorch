use crate::lenient::{Lenient, Skipped};
use crate::question_refs::{AskExtras, CreatedGroup, SupersedeRejection};
use crate::repo::question_refs;
use crate::{StorageError, entity::SecretGuard};
use event_bus::{AnswerOrigin, UserQuestion};
use rusqlite::{Connection, OptionalExtension, params};

/// Longest answer to one question, in bytes. A forwarded answer is presented as raw text in
/// one 16 KiB lane delivery page (`LANE_DELIVERY_PAGE_BYTES`), so it plus its frame must fit.
pub const MAX_ANSWER_BYTES: usize = 12 * 1024;

#[cfg(test)]
pub(crate) fn create_batch(
    conn: &Connection,
    questions: &[UserQuestion],
) -> Result<(), StorageError> {
    create_group(conn, questions, None, 0).map(drop)
}

/// Creates one group with its references, closing the group it replaces, in one
/// `BEGIN IMMEDIATE`: all of it commits or none of it.
pub(crate) fn create_group(
    conn: &Connection,
    questions: &[UserQuestion],
    extras: Option<&AskExtras>,
    at_ns: i64,
) -> Result<CreatedGroup, StorageError> {
    let requester = questions
        .first()
        .ok_or_else(|| invalid("empty question batch"))?;
    validate_group(questions)?;
    let payloads = questions
        .iter()
        .map(|question| {
            if question.run_id != requester.run_id || question.root_run_id != requester.root_run_id
            {
                return Err(invalid("question batch requester mismatch"));
            }
            prepare(question)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut refs = Vec::new();
    let mut replaced = Vec::new();
    if let Some(extras) = extras {
        if extras.caller_run != requester.run_id {
            return Err(invalid("question batch requester mismatch"));
        }
        question_refs::check_wake(extras)?;
        refs = question_refs::check(&tx, &extras.asking_thread, &extras.refs)?;
        if let Some(group_id) = &extras.supersedes {
            replaced = superseded_members(&tx, extras, group_id)?;
        }
    }
    check_capacity(
        &tx,
        &requester.run_id,
        questions.len().saturating_sub(replaced.len()),
    )?;
    for old in &replaced {
        cancel(&tx, &old.id)?;
    }
    for (question, payload) in questions.iter().zip(payloads) {
        insert(&tx, question, &payload)?;
    }
    if let (Some(extras), Some(old)) = (extras, replaced.first()) {
        question_refs::insert_supersession(&tx, old, requester, &extras.asking_thread, at_ns)?;
    }
    question_refs::insert(&tx, &requester.id, &refs)?;
    if let Some(wake) = extras.and_then(|extras| extras.wake.as_ref()) {
        question_refs::insert_wake(&tx, &requester.id, refs.len(), wake)?;
    }
    let replaced = replaced
        .iter()
        .map(|old| get(&tx, &old.id)?.ok_or_else(|| invalid("replaced question disappeared")))
        .collect::<Result<Vec<_>, _>>()?;
    tx.commit()?;
    Ok(CreatedGroup {
        questions: questions.to_vec(),
        replaced,
    })
}

/// Closes a pending question without an answer.
fn cancel(conn: &Connection, id: &str) -> Result<(), StorageError> {
    let changed = conn.execute(
        "UPDATE user_questions SET cancelled=1, payload=json_set(payload,'$.cancelled',json('true')) \
         WHERE id=?1 AND answered=0 AND cancelled=0",
        [id],
    )?;
    if changed != 1 {
        return Err(invalid("a replaced question could not be closed"));
    }
    Ok(())
}

/// The members of `group_id`, provided `extras` may replace it. A group that is not
/// consistently stored, or not the caller's, is reported as absent whatever its state.
fn superseded_members(
    conn: &Connection,
    extras: &AskExtras,
    group_id: &str,
) -> Result<Vec<UserQuestion>, StorageError> {
    use SupersedeRejection::{Answered, Closed, LaneRouted, NotFound};
    let refuse = StorageError::Supersede;
    let members = supersede_members(conn, group_id)?.ok_or(refuse(NotFound))?;
    let first = &members[0];
    let thread = crate::repo::threads::resolve_thread_id(conn, &first.run_id)?;
    if first.run_id != first.root_run_id || thread.as_deref() != Some(&extras.asking_thread) {
        return Err(refuse(NotFound));
    }
    let mut transferred = conn.prepare_cached(TRANSFER_SQL)?;
    let mut routed =
        conn.prepare_cached("SELECT 1 FROM lane_question_routes WHERE question_id=?1")?;
    let mut lane_routed = false;
    for member in &members {
        if transferred.exists([&member.id])?
            || (extras.caller_run != member.run_id
                && !member.recipient_run_ids.contains(&extras.caller_run))
        {
            return Err(refuse(NotFound));
        }
        lane_routed |= routed.exists([&member.id])?;
    }
    if lane_routed {
        return Err(refuse(LaneRouted));
    }
    if members.iter().any(|member| member.answer.is_some()) {
        return Err(refuse(Answered));
    }
    if members.iter().any(|member| member.cancelled)
        || question_refs::is_superseded(conn, &first.id)?
    {
        return Err(refuse(Closed));
    }
    Ok(members)
}

pub(crate) const TRANSFER_SQL: &str = "SELECT 1 FROM lane_handoff_questions WHERE question_id=?1";

/// The members of `group_id` in slot order, `None` unless every row of the group's ID range
/// agrees with its payload and the group is whole.
fn supersede_members(
    conn: &Connection,
    group_id: &str,
) -> Result<Option<Vec<UserQuestion>>, StorageError> {
    let Some(prefix) = UserQuestion::group_id_prefix(group_id) else {
        return Ok(None);
    };
    let nonce = &group_id["qgroup-".len()..];
    let upper = format!("{}.", &prefix[..prefix.len() - 1]);
    let mut statement = conn.prepare_cached(SUPERSEDE_MEMBERS_SQL)?;
    let mut rows = statement.query(params![prefix, upper])?;
    let mut members: Vec<UserQuestion> = Vec::new();
    while let Some(row) = rows.next()? {
        let (id, run_id, root_run_id, payload) = (
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        );
        let question = match hydrate(conn, &payload) {
            Ok(question) => question,
            Err(error) if error.is_data_decode_error() => return Ok(None),
            Err(error) => return Err(error),
        };
        if question.group_id != group_id
            || question.id != id
            || question.id != UserQuestion::id_for(nonce, question.group_index)
            || question.run_id != run_id
            || question.root_run_id != root_run_id
            || members
                .first()
                .is_some_and(|first| first.run_id != run_id || first.root_run_id != root_run_id)
        {
            return Ok(None);
        }
        members.push(question);
    }
    if members.is_empty() {
        return Ok(None);
    }
    let mut groups = event_bus::QuestionGroups::assemble(members);
    Ok(match (groups.complete.pop(), groups.complete.is_empty()) {
        (Some(whole), true) if groups.incomplete.is_empty() => Some(whole),
        _ => None,
    })
}

pub(crate) const SUPERSEDE_MEMBERS_SQL: &str = "SELECT id,run_id,root_run_id,payload FROM user_questions WHERE id >= ?1 AND id < ?2 AND ((run_id NOT IN (SELECT run_id FROM run_tombstones) AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)) OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=user_questions.id AND l.run_id != user_questions.run_id AND l.run_id NOT IN (SELECT run_id FROM run_tombstones))) ORDER BY id";

/// The questions of one creation call are exactly one group: one ID, title, size and
/// creation time, slots `0..n` in order, and IDs derived from the group's nonce so the
/// members stay resolvable by primary key.
pub(super) fn validate_group(questions: &[UserQuestion]) -> Result<(), StorageError> {
    let first = questions
        .first()
        .ok_or_else(|| invalid("empty question batch"))?;
    let nonce = first
        .group_id
        .strip_prefix("qgroup-")
        .filter(|_| UserQuestion::group_id_prefix(&first.group_id).is_some())
        .ok_or_else(|| invalid("invalid question group ID"))?;
    if questions.len() > 5
        || first.group_size as usize != questions.len()
        || first.group_title.trim().is_empty()
        || first.group_title.len() > 4096
    {
        return Err(invalid(
            "a question group has 1..5 questions and a title of 1..4096 bytes",
        ));
    }
    for (slot, question) in questions.iter().enumerate() {
        if question.group_id != first.group_id
            || question.group_title != first.group_title
            || question.group_size != first.group_size
            || question.created_at_ns != first.created_at_ns
            || question.group_index as usize != slot
            || question.id != UserQuestion::id_for(nonce, slot as u32)
        {
            return Err(invalid("question group members disagree about the group"));
        }
    }
    Ok(())
}

pub(super) fn prepare(question: &UserQuestion) -> Result<String, StorageError> {
    if question.id.is_empty()
        || question.id.len() > 128
        || question.run_id.is_empty()
        || question.run_id.len() > 64
        || question.root_run_id.is_empty()
        || question.root_run_id.len() > 64
        || question.root_name.len() > 1024
        || question.heading.trim().is_empty()
        || question.heading.len() > 128
        || question.body.trim().is_empty()
        || question.body.len() > 4096
        || question.options.len() > 3
        || question
            .options
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 256)
        || question.answer.is_some()
        || question.answer_origin.is_some()
        || question.cancelled
    {
        return Err(invalid(
            "invalid question: heading 1..128 and body 1..4096 bytes, at most 3 options of 1..256 bytes",
        ));
    }
    let payload = serde_json::to_string(question).map_err(|e| invalid(&e.to_string()))?;
    SecretGuard::from_env().check_text("user_question", "payload", &payload)?;
    Ok(payload)
}

pub(super) fn check_capacity(
    conn: &Connection,
    run_id: &str,
    new_count: usize,
) -> Result<(), StorageError> {
    if new_count == 0 {
        return Ok(());
    }
    let capacity = crate::lane_delivery::QuestionCapacity::Requester;
    let count = requester_question_count(conn, run_id)?;
    if count.saturating_add(new_count as u64) > u64::from(capacity.limit()) {
        return Err(StorageError::QuestionCapacity(capacity));
    }
    Ok(())
}

pub(super) fn insert(
    conn: &Connection,
    question: &UserQuestion,
    payload: &str,
) -> Result<(), StorageError> {
    conn.execute("INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload) VALUES (?1,?2,?3,?4,?5)",
        params![question.id, question.run_id, question.root_run_id, question.root_name, payload])?;
    Ok(())
}

/// Unanswered questions that count against one recipient's quota: those the run
/// owns plus those it inherited through `user_question_links`. Answering frees a
/// slot. Questions that are no longer visible (owner run or root tombstoned, with
/// no live inherited recipient), the same set `get` and the pending listings use,
/// are not counted. Creation and attention must use this same count.
pub(super) fn requester_question_count(
    conn: &Connection,
    run_id: &str,
) -> Result<u64, StorageError> {
    Ok(conn.query_row(&requester_question_count_sql(), [run_id], |row| row.get(0))?)
}

/// The statement of [`requester_question_count`]. The candidates are the run's own and linked
/// questions, found by point searches; `+q.answered` keeps the planner from walking every
/// unanswered question instead.
pub(crate) fn requester_question_count_sql() -> String {
    format!(
        "SELECT count(*) FROM user_questions q \
         WHERE q.id IN (SELECT id FROM user_questions WHERE run_id=?1 \
                        UNION SELECT question_id FROM user_question_links WHERE run_id=?1) \
         AND +q.answered=0 AND q.cancelled=0 AND {NEW_FORMAT_Q} \
         AND ((q.run_id NOT IN (SELECT run_id FROM run_tombstones) AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)) \
              OR EXISTS (SELECT 1 FROM user_question_links l2 WHERE l2.question_id=q.id AND l2.run_id != q.run_id AND l2.run_id NOT IN (SELECT run_id FROM run_tombstones)))"
    )
}

/// The statement as it was before the index-only rewrite, kept to prove both count alike.
#[cfg(test)]
pub(crate) fn requester_question_count_sql_v121() -> String {
    format!(
        "SELECT count(*) FROM user_questions q WHERE q.answered=0 AND q.cancelled=0 \
         AND {NEW_FORMAT_Q} \
         AND (q.run_id=?1 OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=q.id AND l.run_id=?1)) \
         AND ((q.run_id NOT IN (SELECT run_id FROM run_tombstones) AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)) \
              OR EXISTS (SELECT 1 FROM user_question_links l2 WHERE l2.question_id=q.id AND l2.run_id != q.run_id AND l2.run_id NOT IN (SELECT run_id FROM run_tombstones)))"
    )
}

/// A stored question written with groups. A record from before them has no group ID
/// and cannot be decoded; it is isolated, never counted as a pending question.
pub(crate) const NEW_FORMAT_Q: &str =
    "(CASE WHEN json_valid(q.payload) THEN json_extract(q.payload,'$.group_id') END) IS NOT NULL";

pub fn get(conn: &Connection, id: &str) -> Result<Option<UserQuestion>, StorageError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT payload FROM user_questions WHERE id=?1 AND ((run_id NOT IN (SELECT run_id FROM run_tombstones) AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)) OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=user_questions.id AND l.run_id != user_questions.run_id AND l.run_id NOT IN (SELECT run_id FROM run_tombstones)))",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    // A record from before groups reads as absent: nothing can act on it.
    Skipped::default()
        .row(json.map(|s| hydrate(conn, &s)).transpose())
        .map(Option::flatten)
}

/// One member's answer in a group submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupAnswerItem {
    pub question_id: String,
    pub answer: String,
    /// The routing revision the submitter saw. Only a pending group is compared.
    pub expected_routing_revision: Option<u64>,
}

/// What a group answer did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupAnswered {
    /// This call stored every answer.
    Saved(Vec<UserQuestion>),
    /// Every member already held exactly these answers from the same answerer. Nothing
    /// was stored, no evidence, notice or wake follows.
    Repeated(Vec<UserQuestion>),
}

impl GroupAnswered {
    pub fn questions(&self) -> &[UserQuestion] {
        match self {
            Self::Saved(questions) | Self::Repeated(questions) => questions,
        }
    }
}

/// The members of `group_id` in slot order, `None` when no question carries it.
///
/// The members are the primary-key range every ID of the group shares, confirmed by
/// the stored group ID. A group that is not provably whole (a member missing or
/// unreadable, a repeated slot, members that disagree about the group) is an error:
/// nothing may be done to part of a group.
pub(crate) fn group_members(
    conn: &Connection,
    group_id: &str,
) -> Result<Option<Vec<UserQuestion>>, StorageError> {
    let Some(prefix) = UserQuestion::group_id_prefix(group_id) else {
        return Ok(None);
    };
    // `-` is followed by `.`: the upper bound of the prefix range.
    let upper = format!("{}.", &prefix[..prefix.len() - 1]);
    let mut statement = conn.prepare_cached(
        "SELECT payload FROM user_questions WHERE id >= ?1 AND id < ?2 AND ((run_id NOT IN (SELECT run_id FROM run_tombstones) AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)) OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=user_questions.id AND l.run_id != user_questions.run_id AND l.run_id NOT IN (SELECT run_id FROM run_tombstones))) ORDER BY id",
    )?;
    let payloads = statement
        .query_map(params![prefix, upper], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut members = Vec::with_capacity(payloads.len());
    for payload in payloads {
        let question = hydrate(conn, &payload)?;
        if question.group_id == group_id {
            members.push(question);
        }
    }
    if members.is_empty() {
        return Ok(None);
    }
    let mut groups = event_bus::QuestionGroups::assemble(members);
    match (
        groups.complete.pop(),
        groups.complete.is_empty(),
        groups.incomplete.is_empty(),
    ) {
        (Some(whole), true, true) => Ok(Some(whole)),
        _ => Err(invalid("question group is incomplete")),
    }
}

/// The responder check of the canonical route; a question with no route has no
/// restriction beyond the caller's own checks.
fn check_responder(
    conn: &Connection,
    id: &str,
    origin: &AnswerOrigin,
) -> Result<Option<String>, StorageError> {
    let canonical: Option<String> = conn
        .query_row(
            "SELECT payload FROM lane_question_routes WHERE question_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(canonical) = &canonical {
        let route: event_bus::lane::QuestionRouting =
            serde_json::from_str(canonical).map_err(|e| invalid(&e.to_string()))?;
        use event_bus::lane::{LaneOperationError, QuestionResponder};
        let permitted = match (&route.responder, origin) {
            (QuestionResponder::User, AnswerOrigin::Host { .. }) => true,
            (
                QuestionResponder::Lead { thread_id },
                AnswerOrigin::LaneLead { thread_id: by, .. },
            ) if thread_id == by => {
                crate::repo::lanes::get(conn, &route.lane_id)?.is_some_and(|l| {
                    l.policy.is_managed()
                        && l.lead_thread_id.as_deref() == Some(by)
                        && l.management_revision == route.management_revision
                })
            }
            _ => false,
        };
        if !permitted {
            return Err(StorageError::LaneOperation(
                LaneOperationError::NotResponder,
            ));
        }
    }
    Ok(canonical)
}

fn check_answer_text(answer: &str) -> Result<(), StorageError> {
    if answer.trim().is_empty() || answer.len() > MAX_ANSWER_BYTES {
        return Err(invalid(&format!(
            "answer must be 1..{MAX_ANSWER_BYTES} bytes"
        )));
    }
    SecretGuard::from_env().check_text("user_question", "answer", answer)
}

fn same_answerer(stored: Option<&AnswerOrigin>, given: &AnswerOrigin) -> bool {
    match (stored, given) {
        // An answer stored before origins were recorded was a person's.
        (Some(AnswerOrigin::Host { .. }) | None, AnswerOrigin::Host { .. }) => true,
        (
            Some(AnswerOrigin::ParentAgent {
                answered_by_run_id: a,
            }),
            AnswerOrigin::ParentAgent {
                answered_by_run_id: b,
            },
        ) => a == b,
        (
            Some(AnswerOrigin::LaneLead { thread_id: a, .. }),
            AnswerOrigin::LaneLead { thread_id: b, .. },
        ) => a == b,
        _ => false,
    }
}

/// Answers every member of one group, or none.
///
/// Everything is decided on the canonical rows inside one `BEGIN IMMEDIATE`: the
/// submitted IDs must be exactly the group's members (in any order, none twice), every
/// member must be answerable by `origin`, each text must be valid and the routing
/// revisions must still be the ones the submitter saw. A failure anywhere leaves the
/// database as it was. A group that already holds exactly these answers from the same
/// answerer is a [`GroupAnswered::Repeated`] success; any other answer is refused.
pub fn answer_group(
    conn: &Connection,
    group_id: &str,
    items: &[GroupAnswerItem],
    origin: &AnswerOrigin,
) -> Result<GroupAnswered, StorageError> {
    if conn.is_autocommit() {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let outcome = answer_group_checked(&tx, group_id, items, origin)?;
        tx.commit()?;
        return Ok(outcome);
    }
    answer_group_checked(conn, group_id, items, origin)
}

pub(crate) fn answer_group_checked(
    conn: &Connection,
    group_id: &str,
    items: &[GroupAnswerItem],
    origin: &AnswerOrigin,
) -> Result<GroupAnswered, StorageError> {
    let members =
        group_members(conn, group_id)?.ok_or_else(|| invalid("unknown question group"))?;
    if members.iter().any(|member| member.cancelled) {
        return Err(StorageError::QuestionCancelled);
    }
    let by_id = items
        .iter()
        .map(|item| (item.question_id.as_str(), item))
        .collect::<std::collections::HashMap<_, _>>();
    if by_id.len() != items.len()
        || items.len() != members.len()
        || members.iter().any(|m| !by_id.contains_key(m.id.as_str()))
    {
        return Err(invalid(
            "answers must name every question of the group exactly once",
        ));
    }
    let mut canonical = Vec::with_capacity(members.len());
    for member in &members {
        canonical.push(check_responder(conn, &member.id, origin)?);
    }
    if matches!(origin, AnswerOrigin::ParentAgent { answered_by_run_id }
        if answered_by_run_id.is_empty() || answered_by_run_id.len() > 64)
    {
        return Err(invalid("answering run ID must be 1..64 bytes"));
    }
    for item in items {
        check_answer_text(&item.answer)?;
    }
    let answered = members
        .iter()
        .filter(|member| member.answer.is_some())
        .count();
    if answered == members.len() {
        let identical = members.iter().all(|member| {
            member.answer.as_deref() == Some(by_id[member.id.as_str()].answer.as_str())
                && same_answerer(member.answer_origin.as_ref(), origin)
        });
        return if identical {
            Ok(GroupAnswered::Repeated(members))
        } else {
            Err(StorageError::QuestionAlreadyAnswered)
        };
    }
    if answered != 0 {
        return Err(invalid("question group is partly answered"));
    }
    for member in &members {
        if let Some(expected) = by_id[member.id.as_str()].expected_routing_revision
            && member.routing_revision != expected
        {
            return Err(StorageError::StaleRevision {
                kind: "routing",
                expected,
                current: member.routing_revision,
            });
        }
    }
    let mut saved = Vec::with_capacity(members.len());
    for (mut member, canonical) in members.into_iter().zip(canonical) {
        let text = &by_id[member.id.as_str()].answer;
        store_answer(conn, &mut member, text, origin, canonical)?;
        saved.push(member);
    }
    Ok(GroupAnswered::Saved(saved))
}

/// One member answered by itself inside the caller's transaction, for a caller that
/// makes the group decision (the lane lead's `lane_answer`) and has already proved the
/// submitted members are the group. First answer wins: an answered member is refused.
pub(crate) fn answer_member(
    conn: &Connection,
    question: &mut UserQuestion,
    answer: &str,
    origin: &AnswerOrigin,
) -> Result<(), StorageError> {
    if question.cancelled {
        return Err(StorageError::QuestionCancelled);
    }
    let canonical = check_responder(conn, &question.id, origin)?;
    check_answer_text(answer)?;
    if question.answer.is_some() {
        return Err(StorageError::QuestionAlreadyAnswered);
    }
    store_answer(conn, question, answer, origin, canonical)
}

/// Writes one member's answer inside the caller's transaction. A person's answer to a
/// question the lead handed to the user keeps the same return path: the route and its
/// durable notices are written in this same transaction, so neither a rejected answer
/// nor a crash can leave a committed answer without its lane notification.
pub(crate) fn store_answer(
    conn: &Connection,
    question: &mut UserQuestion,
    answer: &str,
    origin: &AnswerOrigin,
    canonical: Option<String>,
) -> Result<(), StorageError> {
    let id = question.id.clone();
    let mut user_answered = None;
    if matches!(origin, AnswerOrigin::Host { .. })
        && let Some(canonical) = canonical
    {
        let mut route: event_bus::lane::QuestionRouting =
            serde_json::from_str(&canonical).map_err(|e| invalid(&e.to_string()))?;
        route.routing_revision = route
            .routing_revision
            .checked_add(1)
            .ok_or(StorageError::OutOfRange("routing revision"))?;
        let payload = serde_json::to_string(&route).map_err(|e| invalid(&e.to_string()))?;
        conn.execute(
            "UPDATE lane_question_routes SET routing_revision=?2,payload=?3 WHERE question_id=?1",
            params![id, route.routing_revision, payload],
        )?;
        question.routing_revision = route.routing_revision;
        let at_ns = crate::system_time_to_ns(std::time::SystemTime::now())?;
        user_answered = Some((route.clone(), at_ns));
        crate::repo::lane_delivery::enqueue(
            conn,
            event_bus::lane::LaneNotification {
                notification_id: String::new(),
                lane_id: route.lane_id,
                management_revision: route.management_revision,
                source_thread_id: route.requester.thread_id.clone(),
                destination_thread_id: route.requester.thread_id,
                kind: event_bus::lane::LaneNotificationKind::Answer {
                    question_id: id.clone(),
                    routing_revision: route.routing_revision,
                },
                report_seq: None,
                created_at_ns: at_ns,
            },
        )?;
    }
    question.answer = Some(answer.into());
    question.answer_origin = Some(origin.clone());
    let payload = serde_json::to_string(question).map_err(|e| invalid(&e.to_string()))?;
    // The checked UPDATE is the first-answer-wins fence on the answer itself, not on
    // each recipient.
    let updated = conn.execute(
        "UPDATE user_questions SET payload=?2,answered=1 WHERE id=?1 AND answered=0 AND cancelled=0",
        params![id, payload],
    )?;
    if updated != 1 {
        if get(conn, &id)?.is_some_and(|stored| stored.cancelled) {
            return Err(StorageError::QuestionCancelled);
        }
        return Err(StorageError::QuestionAlreadyAnswered);
    }
    // The lead hears of the answer only after it is stored: a remote lead's notice carries the
    // question as the journal reads it in this transaction.
    if let Some((route, at_ns)) = user_answered {
        crate::repo::lane_delivery::notify_lead_of_user_answer(conn, &route, at_ns)?;
    }
    Ok(())
}

/// Every question the run owns or inherited, answered or not, oldest first.
///
/// This is the run's answer history, not its quota: only unanswered questions
/// count against the 32-question capacity (`requester_question_count`). A run
/// restores and injects answers from this complete list, so it must never be
/// truncated or fail once the lifetime total passes the capacity; omitting a
/// delivered answer would make a restored run inject it again.
pub fn for_run(conn: &Connection, run_id: &str) -> Result<Vec<UserQuestion>, StorageError> {
    Ok(for_run_ordered(conn, run_id)?
        .into_iter()
        .map(|(_, question)| question)
        .collect())
}

/// [`for_run`] with each question's creation order: the insertion row id, which grows with
/// every question the core stores and so orders questions of different runs as well.
pub fn for_run_ordered(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<(u64, UserQuestion)>, StorageError> {
    Ok(for_run_ordered_lenient(conn, run_id)?.value)
}

/// [`for_run_ordered`] that also counts a question that does not decode: its
/// row, its payload, its stored route or its recipient links. A failure of the statements
/// that read the route and links that is not a decode failure still fails the read.
pub(crate) fn for_run_ordered_lenient(
    conn: &Connection,
    run_id: &str,
) -> Result<Lenient<Vec<(u64, UserQuestion)>>, StorageError> {
    let mut skipped = Skipped::default();
    let mut questions = Vec::new();
    let mut statement = conn.prepare_cached(FOR_RUN_SQL)?;
    let mut rows = statement.query([run_id])?;
    while let Some(row) = rows.next()? {
        let columns: rusqlite::Result<(u64, String)> = row
            .get(0)
            .and_then(|order| row.get(1).map(|payload| (order, payload)));
        let Some((order, payload)) = skipped.row(columns.map_err(StorageError::from))? else {
            continue;
        };
        if let Some(question) = skipped.row(hydrate(conn, &payload))? {
            questions.push((order, question));
        }
    }
    Ok(skipped.finish(questions))
}

// One OR EXISTS filter can use neither run index and scans every question. The
// branches are disjoint (owned vs. owned by another run) and the link key allows
// one row per question and run, so UNION ALL returns exactly the same rows.
const FOR_RUN_SQL: &str = "SELECT r, payload FROM (\
     SELECT q.rowid AS r, q.payload FROM user_questions q \
     WHERE q.run_id=?1 AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones) \
     UNION ALL \
     SELECT q.rowid, q.payload FROM user_question_links l \
     JOIN user_questions q ON q.id=l.question_id \
     WHERE l.run_id=?1 AND q.run_id != ?1) \
     WHERE ?1 NOT IN (SELECT run_id FROM run_tombstones) ORDER BY r";

/// Explicit continuation inheritance; caller-chosen IDs must already belong to
/// source. Links preserve the original requester's provenance in the payload.
pub fn bind(
    conn: &Connection,
    source: &str,
    target: &str,
    ids: &[String],
) -> Result<(), StorageError> {
    if source.is_empty() || target.is_empty() || source.len() > 64 || target.len() > 64 {
        return Err(invalid("invalid question inheritance"));
    }
    // Nothing may be inherited from, or handed to, a run a retention deleted.
    for run_id in [source, target] {
        let deleted: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = ?1)",
            [run_id],
            |row| row.get(0),
        )?;
        if deleted {
            return Err(StorageError::Tombstoned {
                run_id: Some(run_id.to_owned()),
                thread_id: None,
            });
        }
    }
    // Inheritance carries the whole answer history, so only the unanswered
    // questions are bounded: the same quota creation and attention count.
    let source_questions = for_run(conn, source)?
        .into_iter()
        .map(|question| {
            let pending = question.is_pending();
            (question.id, pending)
        })
        .collect::<std::collections::HashMap<_, _>>();
    let mut unanswered = for_run(conn, target)?
        .into_iter()
        .filter(UserQuestion::is_pending)
        .map(|question| question.id)
        .collect::<std::collections::HashSet<_>>();
    for id in ids {
        match source_questions.get(id) {
            None => {
                return Err(invalid(
                    "question inheritance source does not own every question",
                ));
            }
            Some(true) => {
                unanswered.insert(id.clone());
            }
            Some(false) => {}
        }
    }
    if unanswered.len() > crate::lane_delivery::QuestionCapacity::Requester.limit() as usize {
        return Err(invalid("question recipient limit reached (32 unanswered)"));
    }
    let transaction = conn.unchecked_transaction()?;
    for id in ids {
        transaction.execute(
            "INSERT OR IGNORE INTO user_question_links(question_id,run_id) VALUES (?1,?2)",
            params![id, target],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

pub fn recipients(conn: &Connection, id: &str) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT run_id FROM user_questions WHERE id=?1 AND run_id NOT IN (SELECT run_id FROM run_tombstones) AND root_run_id NOT IN (SELECT run_id FROM run_tombstones) \
         UNION SELECT l.run_id FROM user_question_links l WHERE l.question_id=?1 AND l.run_id NOT IN (SELECT run_id FROM run_tombstones) \
         AND EXISTS (SELECT 1 FROM user_questions q WHERE q.id=l.question_id AND (q.run_id != l.run_id OR q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)))",
    )?;
    let rows = statement.query_map([id], |row| row.get(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn pending(conn: &Connection) -> Result<Vec<UserQuestion>, StorageError> {
    list(
        conn,
        "SELECT payload FROM user_questions WHERE answered=0 AND cancelled=0 AND ?1='' AND ((run_id NOT IN (SELECT run_id FROM run_tombstones) AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)) OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=user_questions.id AND l.run_id != user_questions.run_id AND l.run_id NOT IN (SELECT run_id FROM run_tombstones))) ORDER BY rowid DESC",
        "",
    )
}

fn list(conn: &Connection, sql: &str, arg: &str) -> Result<Vec<UserQuestion>, StorageError> {
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map([arg], |row| row.get::<_, String>(0))?;
    let mut skipped = Skipped::default();
    let mut questions = Vec::new();
    for payload in rows {
        if let Some(question) = skipped.row(hydrate(conn, &payload?))? {
            questions.push(question);
        }
    }
    Ok(questions)
}

fn hydrate(conn: &Connection, payload: &str) -> Result<UserQuestion, StorageError> {
    let mut question: UserQuestion =
        serde_json::from_str(payload).map_err(|e| invalid(&e.to_string()))?;
    if question.cancelled && (question.answer.is_some() || question.answer_origin.is_some()) {
        return Err(invalid("a cancelled question carries an answer"));
    }
    if let Some(route) = crate::repo::lane_delivery::routing(conn, &question.id)? {
        question.responder = Some(route.responder);
        question.routing_revision = route.routing_revision;
        question.management_revision = Some(route.management_revision);
    } else {
        // No canonical route means legacy routing, never a stale serialized Lead.
        question.responder = None;
        question.routing_revision = 0;
        question.management_revision = None;
    }
    // Links, not a stale event/payload projection, are canonical consumer routing.
    // Insertion order retains the continuation path, including across restarts.
    let mut statement = conn.prepare_cached(
        "SELECT run_id FROM user_question_links WHERE question_id=?1 AND run_id NOT IN (SELECT run_id FROM run_tombstones) ORDER BY rowid",
    )?;
    question.recipient_run_ids = statement
        .query_map([&question.id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(question)
}

/// Questions stored before groups existed, as far as they can be told without reading
/// their payload: only the `answered` and `cancelled` columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegacyQuestionCounts {
    /// Unanswered when the format changed. Nobody can answer them any more, so the
    /// agent has to ask again.
    pub pending: u32,
    /// Answered or cancelled. A readable-history loss only; nothing waits on them.
    pub unreadable_history: u32,
}

/// Where unreadable pending questions are stuck: the conversation, and the lane when
/// the question belonged to one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyPendingQuestions {
    pub thread_id: Option<String>,
    pub lane_id: Option<String>,
    pub count: u32,
}

pub fn legacy_counts_for_run(
    conn: &Connection,
    run_id: &str,
) -> Result<LegacyQuestionCounts, StorageError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT q.answered, q.cancelled FROM user_questions q \
         WHERE NOT ({NEW_FORMAT_Q}) \
         AND (q.run_id=?1 OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=q.id AND l.run_id=?1)) \
         AND q.run_id NOT IN (SELECT run_id FROM run_tombstones) \
         AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)"
    ))?;
    let mut counts = LegacyQuestionCounts::default();
    for row in statement.query_map([run_id], |row| {
        Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?))
    })? {
        let (answered, cancelled) = row?;
        if answered || cancelled {
            counts.unreadable_history += 1;
        } else {
            counts.pending += 1;
        }
    }
    Ok(counts)
}

/// Unreadable pending questions of every conversation and lane, grouped by where they
/// are stuck. Terminal legacy rows are not listed: no one has to act on them.
pub fn legacy_pending(conn: &Connection) -> Result<Vec<LegacyPendingQuestions>, StorageError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT q.root_name, r.requester_thread_id, r.lane_id FROM user_questions q \
         LEFT JOIN lane_question_routes r ON r.question_id=q.id \
         WHERE q.answered=0 AND q.cancelled=0 AND NOT ({NEW_FORMAT_Q}) \
         AND q.run_id NOT IN (SELECT run_id FROM run_tombstones) \
         AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)"
    ))?;
    let mut grouped: std::collections::BTreeMap<(Option<String>, Option<String>), u32> =
        std::collections::BTreeMap::new();
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (root_name, route_thread, lane_id) = row?;
        let thread = route_thread.or_else(|| {
            ["Worker", "Orchestrator"].into_iter().find_map(|role| {
                root_name
                    .strip_prefix(&format!("chat:{role}:"))
                    .map(str::to_owned)
            })
        });
        *grouped.entry((thread, lane_id)).or_default() += 1;
    }
    Ok(grouped
        .into_iter()
        .map(|((thread_id, lane_id), count)| LegacyPendingQuestions {
            thread_id,
            lane_id,
            count,
        })
        .collect())
}

fn invalid(message: &str) -> StorageError {
    StorageError::Serialization(message.into())
}

#[cfg(test)]
mod tests;
