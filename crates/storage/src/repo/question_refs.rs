//! SQL of `user_question_refs` and `user_question_supersessions`, and the creation-time check of
//! what a reference names. Every function reads or writes through the caller's transaction.
use event_bus::UserQuestion;
use rusqlite::{Connection, params};

use crate::entity::SecretGuard;
use crate::lenient::{Lenient, Skipped};
use crate::question_refs::{
    AskExtras, AskRef, MAX_GROUP_REF_ROWS, MAX_QUESTION_REFS, MAX_WAKE_ID_BYTES, MAX_WAKE_REFS,
    QuestionGroupRefs, QuestionRefOrigin, QuestionRefRejection, QuestionRefTarget,
    StoredQuestionRef, SupersessionRow, WakeAttachment, WakeRef, WakeSummary, canonical_run_id,
};
use crate::ref_targets::{RefTargetFacts, RefTargetKey, RefTargetMiss};
use crate::{StorageError, repo::ref_targets};

type CheckedRef = (QuestionRefOrigin, QuestionRefTarget);

/// Checks that the wake attachment and the explicit origins of `extras` agree. The wake
/// sources are observations of the host, not claims of the model, so their targets are not
/// checked here.
pub(super) fn check_wake(extras: &AskExtras) -> Result<(), StorageError> {
    if wake_is_consistent(extras) {
        Ok(())
    } else {
        Err(StorageError::Serialization("wake attachment".into()))
    }
}

fn wake_is_consistent(extras: &AskExtras) -> bool {
    let mut named_and_woke = 0_u32;
    for (named, origin) in &extras.refs {
        match origin {
            QuestionRefOrigin::Lead => {}
            QuestionRefOrigin::Wake => return false,
            QuestionRefOrigin::LeadAndWake => {
                if !matches!(named, AskRef::LaneReport { .. } | AskRef::Run { .. }) {
                    return false;
                }
                named_and_woke += 1;
            }
        }
    }
    let Some(wake) = &extras.wake else {
        return named_and_woke == 0;
    };
    let id = |id: &str| {
        (1..=MAX_WAKE_ID_BYTES).contains(&id.len())
            && id.bytes().all(|byte| byte.is_ascii_graphic())
    };
    let storable = |source: &WakeRef| match source {
        WakeRef::LaneReport { lane_id, seq } => id(lane_id) && *seq >= 1,
        WakeRef::Run { run_id } => canonical_run_id(run_id),
        WakeRef::Reminder { id: reminder } => id(reminder),
    };
    let counted = u32::try_from(wake.refs.len())
        .ok()
        .and_then(|listed| named_and_woke.checked_add(listed))
        .and_then(|sum| sum.checked_add(wake.omitted))
        .and_then(|sum| sum.checked_add(u32::from(wake.overflow)));
    wake.refs.len() <= MAX_WAKE_REFS
        && wake.refs.iter().all(storable)
        && counted == Some(wake.total)
}

/// Stores the wake sources after the explicit references, and the counts of the group.
pub(super) fn insert_wake(
    conn: &Connection,
    first_question_id: &str,
    start: usize,
    wake: &WakeAttachment,
) -> Result<(), StorageError> {
    for (offset, source) in wake.refs.iter().enumerate() {
        let target = match source.clone() {
            WakeRef::LaneReport { lane_id, seq } => QuestionRefTarget::LaneReport { lane_id, seq },
            WakeRef::Run { run_id } => QuestionRefTarget::Run { run_id },
            WakeRef::Reminder { id } => QuestionRefTarget::Reminder { id },
        };
        insert_row(
            conn,
            first_question_id,
            start + offset,
            QuestionRefOrigin::Wake,
            &target,
        )?;
    }
    conn.execute(
        "INSERT INTO user_question_wake(first_question_id,omitted,total,overflow,incomplete) VALUES (?1,?2,?3,?4,?5)",
        params![
            first_question_id,
            wake.omitted,
            wake.total,
            wake.overflow,
            wake.incomplete
        ],
    )?;
    Ok(())
}

/// Checks every named ref against what `asking_thread` may refer to and returns what to store.
/// One refusal refuses them all.
pub(super) fn check(
    conn: &Connection,
    asking_thread: &str,
    refs: &[(AskRef, QuestionRefOrigin)],
) -> Result<Vec<CheckedRef>, StorageError> {
    if refs.len() > MAX_QUESTION_REFS {
        return Err(StorageError::Serialization("too many question refs".into()));
    }
    refs.iter()
        .enumerate()
        .map(|(index, (named, origin))| {
            let refused = |reason| StorageError::QuestionRef {
                index,
                kind: named.kind(),
                reason,
            };
            let target = match target_of(conn, asking_thread, named) {
                Ok(Some(target)) => target,
                Ok(None) => return Err(refused(QuestionRefRejection::OutOfScopeOrMissing)),
                Err(error) if error.is_data_decode_error() => {
                    return Err(refused(QuestionRefRejection::Unreadable));
                }
                Err(error) => return Err(error),
            };
            SecretGuard::from_env().check_text("user_question_ref", "target", &target.encode()?)?;
            Ok((*origin, target))
        })
        .collect()
}

/// What to store for `named`, `None` when the asking thread has no such target.
fn target_of(
    conn: &Connection,
    asking_thread: &str,
    named: &AskRef,
) -> Result<Option<QuestionRefTarget>, StorageError> {
    let find = |owner: &str,
                key: RefTargetKey|
     -> Result<Result<RefTargetFacts, RefTargetMiss>, StorageError> {
        ref_targets::check(conn, owner, &key)
    };
    Ok(match named {
        AskRef::Artifact { id } => {
            let Some(owner_thread) = ref_targets::artifact_owner(conn, asking_thread, id)? else {
                return Ok(None);
            };
            find(
                &owner_thread,
                RefTargetKey::Artifact {
                    artifact_id: id.clone(),
                },
            )?
            .ok()
            .map(|_| QuestionRefTarget::Artifact {
                id: id.clone(),
                owner_thread,
            })
        }
        AskRef::PullRequest { key } => {
            match find(
                asking_thread,
                RefTargetKey::PullRequest { key: key.clone() },
            )? {
                Ok(RefTargetFacts::PullRequest { link }) => Some(QuestionRefTarget::PullRequest {
                    repo: link.key.repository,
                    number: link.key.number,
                    link_id: link.link_id,
                }),
                _ => None,
            }
        }
        AskRef::LaneReport { lane_id, seq } => find(
            asking_thread,
            RefTargetKey::LaneReport {
                lane_id: lane_id.clone(),
                seq: *seq,
            },
        )?
        .ok()
        .map(|_| QuestionRefTarget::LaneReport {
            lane_id: lane_id.clone(),
            seq: *seq,
        }),
        AskRef::PlanTask { task_id } => find(
            asking_thread,
            RefTargetKey::PlanTask {
                task_id: task_id.clone(),
            },
        )?
        .ok()
        .map(|_| QuestionRefTarget::PlanTask {
            task_id: task_id.clone(),
        }),
        AskRef::Run { run_id } => find(
            asking_thread,
            RefTargetKey::Run {
                run_id: run_id.clone(),
            },
        )?
        .ok()
        .map(|_| QuestionRefTarget::Run {
            run_id: run_id.clone(),
        }),
    })
}

/// Whether `stored` is what `named` asked for, whatever was derived when it was checked.
pub(super) fn names_same(named: &AskRef, stored: &QuestionRefTarget) -> bool {
    match (named, stored) {
        (
            AskRef::LaneReport { lane_id, seq },
            QuestionRefTarget::LaneReport {
                lane_id: other,
                seq: other_seq,
            },
        ) => lane_id == other && seq == other_seq,
        (AskRef::Artifact { id }, QuestionRefTarget::Artifact { id: other, .. }) => id == other,
        (AskRef::PullRequest { key }, QuestionRefTarget::PullRequest { repo, number, .. }) => key
            .normalized()
            .is_ok_and(|key| &key.repository == repo && key.number == *number),
        (AskRef::PlanTask { task_id }, QuestionRefTarget::PlanTask { task_id: other }) => {
            task_id == other
        }
        (AskRef::Run { run_id }, QuestionRefTarget::Run { run_id: other }) => run_id == other,
        _ => false,
    }
}

pub(super) fn insert(
    conn: &Connection,
    first_question_id: &str,
    refs: &[CheckedRef],
) -> Result<(), StorageError> {
    for (position, (origin, target)) in refs.iter().enumerate() {
        insert_row(conn, first_question_id, position, *origin, target)?;
    }
    Ok(())
}

fn insert_row(
    conn: &Connection,
    first_question_id: &str,
    position: usize,
    origin: QuestionRefOrigin,
    target: &QuestionRefTarget,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO user_question_refs(first_question_id,position,kind,target,origin) VALUES (?1,?2,?3,?4,?5)",
        params![
            first_question_id,
            position as i64,
            target.kind(),
            target.encode()?,
            origin.as_str()
        ],
    )?;
    Ok(())
}

pub(super) fn insert_supersession(
    conn: &Connection,
    old: &UserQuestion,
    new: &UserQuestion,
    thread_id: &str,
    at_ns: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO user_question_supersessions(old_first_question_id,new_first_question_id,thread_id,replaced_created_at_ns,superseded_at_ns) VALUES (?1,?2,?3,?4,?5)",
        params![old.id, new.id, thread_id, old.created_at_ns, at_ns],
    )?;
    Ok(())
}

pub(super) fn is_superseded(
    conn: &Connection,
    first_question_id: &str,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM user_question_supersessions WHERE old_first_question_id=?1)",
        [first_question_id],
        |row| row.get(0),
    )?)
}

pub(crate) const GROUP_REFS_SQL: &str = "SELECT position,kind,target,origin FROM user_question_refs \
     WHERE first_question_id=?1 ORDER BY position LIMIT ?2";

pub(crate) fn group_refs(
    conn: &Connection,
    group_id: &str,
) -> Result<QuestionGroupRefs, StorageError> {
    let mut found = QuestionGroupRefs::default();
    let Some(prefix) = UserQuestion::group_id_prefix(group_id) else {
        return Ok(found);
    };
    let mut statement = conn.prepare_cached(GROUP_REFS_SQL)?;
    let mut rows = statement.query(params![format!("{prefix}0"), MAX_GROUP_REF_ROWS as i64 + 1])?;
    let mut read = 0;
    while let Some(row) = rows.next()? {
        if read == MAX_GROUP_REF_ROWS {
            found.beyond = true;
            break;
        }
        read += 1;
        match stored(row) {
            Ok(entry) => found.refs.push(entry),
            Err(error) if error.is_data_decode_error() => found.skipped += 1,
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

fn stored(row: &rusqlite::Row<'_>) -> Result<StoredQuestionRef, StorageError> {
    let kind: String = row.get(1)?;
    let target: String = row.get(2)?;
    let origin: String = row.get(3)?;
    Ok(StoredQuestionRef {
        position: row.get(0)?,
        origin: QuestionRefOrigin::parse(&origin)?,
        target: QuestionRefTarget::decode(&kind, &target)?,
    })
}

pub(crate) const WAKE_SUMMARY_SQL: &str = "SELECT omitted,total,overflow,incomplete \
     FROM user_question_wake WHERE first_question_id=?1";

pub(crate) fn wake_summary(
    conn: &Connection,
    group_id: &str,
) -> Result<Lenient<Option<WakeSummary>>, StorageError> {
    let mut skipped = Skipped::default();
    let Some(prefix) = UserQuestion::group_id_prefix(group_id) else {
        return Ok(skipped.finish(None));
    };
    let mut statement = conn.prepare_cached(WAKE_SUMMARY_SQL)?;
    let mut rows = statement.query([format!("{prefix}0")])?;
    let summary = match rows.next()? {
        Some(row) => skipped.row(summary(row))?,
        None => None,
    };
    Ok(skipped.finish(summary))
}

fn summary(row: &rusqlite::Row<'_>) -> Result<WakeSummary, StorageError> {
    Ok(WakeSummary {
        omitted: row.get(0)?,
        total: row.get(1)?,
        overflow: row.get(2)?,
        incomplete: row.get(3)?,
    })
}

pub(crate) const SUPERSESSIONS_SQL: &str = "SELECT old_first_question_id,new_first_question_id,replaced_created_at_ns \
     FROM user_question_supersessions WHERE thread_id=?1";

pub(crate) fn supersessions_lenient(
    conn: &Connection,
    thread_id: &str,
) -> Result<Lenient<Vec<SupersessionRow>>, StorageError> {
    let mut statement = conn.prepare_cached(SUPERSESSIONS_SQL)?;
    let mut rows = statement.query([thread_id])?;
    let mut found = Vec::new();
    let mut skipped = Skipped::default();
    while let Some(row) = rows.next()? {
        if let Some(entry) = skipped.row(supersession(row))? {
            found.push(entry);
        }
    }
    Ok(skipped.finish(found))
}

fn supersession(row: &rusqlite::Row<'_>) -> Result<SupersessionRow, StorageError> {
    let group_of = |first_id: String| {
        first_id
            .strip_prefix("question-")
            .and_then(|rest| rest.strip_suffix("-0"))
            .map(|nonce| format!("qgroup-{nonce}"))
            .filter(|group| UserQuestion::group_id_prefix(group).is_some())
            .ok_or_else(|| StorageError::Serialization("not a group's first question".into()))
    };
    Ok(SupersessionRow {
        old_group: group_of(row.get(0)?)?,
        new_group: group_of(row.get(1)?)?,
        replaced_created_at_ns: row.get(2)?,
    })
}

#[cfg(test)]
mod tests;
