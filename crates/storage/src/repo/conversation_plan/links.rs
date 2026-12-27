//! The link rows of the plan tables and the two runtime calls that use them (see
//! `crate::conversation_plan::links` for the rules).

use std::collections::HashSet;

use event_bus::{PlanChangeCause, PlanTaskStatus};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::{
    PlanRow, Revision, WriteOutcome, commit_staged, ensure_live_thread, guard_texts, load_tree,
    plan_row, reject, stage_revision, to_i64, unchanged,
};
use crate::conversation_plan::{
    CurrentPlanLink, PlanApplied, PlanLinkBind, PlanLinkKind, PlanLinkOutcome, PlanLinkProjection,
    PlanLinkTarget, PlanLinkView, PlanNodeLinkRead, PlanOperation, PlanRejection, PlanTree,
    ProjectionGuard, TaskRef, plan_id_for_thread,
};
use crate::entity::SecretGuard;
use crate::lenient::{Lenient, Skipped};
use crate::repo::cloud_environments::NewCloudBinding;
use crate::repo::event::EventAccounting;
use crate::{HardLimits, StorageError};

const LINK_REF: &str = "link";

struct LinkRow {
    kind: PlanLinkKind,
    source_id: String,
    plan_id: String,
    task_id: String,
    owner_thread_id: String,
    parent_run_id: Option<String>,
    generation: u64,
    stamp: u64,
    active: bool,
}

const COLUMNS: &str = "source_kind, source_id, plan_id, task_id, owner_thread_id, parent_run_id, \
                       generation, source_stamp, state";

fn link_row(row: &rusqlite::Row<'_>) -> Result<LinkRow, rusqlite::Error> {
    let kind: String = row.get(0)?;
    let generation: i64 = row.get(6)?;
    let stamp: i64 = row.get(7)?;
    let state: String = row.get(8)?;
    Ok(LinkRow {
        kind: PlanLinkKind::parse(&kind).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                "unknown plan link kind".into(),
            )
        })?,
        source_id: row.get(1)?,
        plan_id: row.get(2)?,
        task_id: row.get(3)?,
        owner_thread_id: row.get(4)?,
        parent_run_id: row.get(5)?,
        generation: u64::try_from(generation).unwrap_or(0),
        stamp: u64::try_from(stamp).unwrap_or(0),
        active: state == "active",
    })
}

impl From<LinkRow> for PlanLinkView {
    fn from(row: LinkRow) -> Self {
        Self {
            kind: row.kind,
            source_id: row.source_id,
            plan_id: row.plan_id,
            task_id: row.task_id,
            owner_thread_id: row.owner_thread_id,
            parent_run_id: row.parent_run_id,
            generation: row.generation,
            stamp: row.stamp,
            active: row.active,
        }
    }
}

fn find(
    conn: &Connection,
    kind: PlanLinkKind,
    source_id: &str,
) -> Result<Option<LinkRow>, StorageError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM conversation_plan_links \
                 WHERE source_kind = ?1 AND source_id = ?2"
            ),
            params![kind.as_str(), source_id],
            link_row,
        )
        .optional()?)
}

/// The task IDs of the plan that an active link keeps in step with a source.
pub(super) fn active_task_ids(
    conn: &Connection,
    plan_id: &str,
) -> Result<HashSet<String>, StorageError> {
    let mut statement = conn.prepare_cached(
        "SELECT task_id FROM conversation_plan_links WHERE plan_id = ?1 AND state = 'active'",
    )?;
    let ids = statement
        .query_map([plan_id], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(ids)
}

fn release(conn: &Connection, plan_id: &str, task_ids: &[String]) -> Result<(), StorageError> {
    let mut statement = conn.prepare_cached(
        "UPDATE conversation_plan_links SET state = 'released' \
         WHERE plan_id = ?1 AND task_id = ?2 AND state = 'active'",
    )?;
    for task_id in task_ids {
        statement.execute(params![plan_id, task_id])?;
    }
    Ok(())
}

fn release_source(
    conn: &Connection,
    kind: PlanLinkKind,
    source_id: &str,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE conversation_plan_links SET state = 'released' \
         WHERE source_kind = ?1 AND source_id = ?2 AND state = 'active'",
        params![kind.as_str(), source_id],
    )?;
    Ok(())
}

/// Ends the links of the plan the model's batch changed in a way that takes the leaf out of
/// the runtime's hands: removed, no longer a leaf, or holding another state.
pub(super) fn release_changed(
    conn: &Connection,
    old: &PlanTree,
    new: &PlanTree,
) -> Result<(), StorageError> {
    let tracked = active_task_ids(conn, &old.plan_id)?;
    let ended = tracked
        .into_iter()
        .filter(
            |task_id| match (old.nodes.get(task_id), new.nodes.get(task_id)) {
                (_, None) => true,
                (Some(before), Some(after)) => {
                    !after.children.is_empty() || before.status != after.status
                }
                (None, Some(_)) => false,
            },
        )
        .collect::<Vec<_>>();
    release(conn, &old.plan_id, &ended)
}

/// Ends every link of the plan now held by `thread_id`.
pub(super) fn release_plan_of_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE conversation_plan_links SET state = 'released' WHERE state = 'active' \
         AND plan_id IN (SELECT plan_id FROM conversation_plans WHERE thread_id = ?1)",
        [thread_id],
    )?;
    Ok(())
}

fn insert(
    conn: &Connection,
    bind: &PlanLinkBind,
    plan_id: &str,
    task_id: &str,
    now_ns: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO conversation_plan_links(source_kind, source_id, plan_id, task_id, \
         owner_thread_id, parent_run_id, generation, source_stamp, state, created_ns) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'active',?9)",
        params![
            bind.source.kind.as_str(),
            bind.source.source_id,
            plan_id,
            task_id,
            bind.thread_id,
            bind.source.parent_run_id,
            to_i64(bind.source.generation, "plan link generation")?,
            to_i64(bind.stamp, "plan link stamp")?,
            now_ns,
        ],
    )?;
    Ok(())
}

fn raise_stamp(
    conn: &Connection,
    kind: PlanLinkKind,
    source_id: &str,
    stamp: u64,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE conversation_plan_links SET source_stamp = ?3 \
         WHERE source_kind = ?1 AND source_id = ?2 AND source_stamp < ?3",
        params![kind.as_str(), source_id, to_i64(stamp, "plan link stamp")?],
    )?;
    Ok(())
}

fn status_update(task_id: &str, status: PlanTaskStatus) -> PlanOperation {
    PlanOperation::Update {
        task: TaskRef::Id(task_id.to_owned()),
        title: None,
        description: None,
        result: None,
        blocker: None,
        weight: None,
        status: Some(status),
    }
}

fn nothing(link: PlanLinkOutcome) -> WriteOutcome {
    let applied = PlanApplied {
        plan_id: None,
        revision: 0,
        changed: false,
        progress: event_bus::PlanProgress::default(),
        created: Vec::new(),
        event: None,
        link: Some(link),
    };
    (applied, 0, 0)
}

fn check_target(
    old: &PlanTree,
    existing: Option<&PlanRow>,
    task_id: &str,
    taken: &HashSet<String>,
) -> Result<(), PlanRejection> {
    let own = task_id
        .split_once(':')
        .is_some_and(|(plan, _)| plan == old.plan_id);
    if !own && task_id.contains(':') {
        return Err(PlanRejection::ForeignTask(task_id.to_owned()));
    }
    let node = existing
        .and(own.then_some(()))
        .and_then(|()| old.nodes.get(task_id))
        .ok_or_else(|| PlanRejection::UnknownTask(task_id.to_owned()))?;
    if !node.children.is_empty() {
        return Err(PlanRejection::LinkTargetNotLeaf(task_id.to_owned()));
    }
    if node.status == Some(PlanTaskStatus::Completed) {
        return Err(PlanRejection::LinkTargetCompleted(task_id.to_owned()));
    }
    if taken.contains(task_id) {
        return Err(PlanRejection::LinkTargetTaken(task_id.to_owned()));
    }
    Ok(())
}

/// A bind written into an open transaction that is not committed yet.
enum BindStaged {
    /// Nothing was written: the source already had a link, or the leaf already held the state.
    Nothing(PlanApplied),
    /// A revision (and the link) was written; the accounting is what the commit settles.
    Revision(super::Staged),
}

/// Links a source to a leaf: takes the named leaf or adds a top-level one, sets its first
/// state, and records the link, all in one transaction and one revision.
pub(super) fn bind(
    conn: &Connection,
    bind: PlanLinkBind,
    limits: &HardLimits,
    accounting: &mut EventAccounting,
) -> Result<WriteOutcome, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    match bind_in(&tx, &bind, limits, accounting)? {
        BindStaged::Nothing(applied) => {
            tx.commit()?;
            Ok((applied, 0, 0))
        }
        BindStaged::Revision(staged) => commit_staged(tx, staged, accounting),
    }
}

/// [`bind`] inside a transaction the caller opened and commits (or drops, which leaves
/// nothing of the bind behind).
fn bind_in(
    tx: &Transaction<'_>,
    bind: &PlanLinkBind,
    limits: &HardLimits,
    accounting: &EventAccounting,
) -> Result<BindStaged, StorageError> {
    if bind.thread_id.is_empty() || bind.source.source_id.is_empty() {
        return Err(StorageError::Serialization(
            "a plan link needs a thread and a source".into(),
        ));
    }
    let guard = SecretGuard::from_env();
    guard.check_text("conversation_plan", "source_id", &bind.source.source_id)?;
    if let Some(run) = &bind.source.parent_run_id {
        guard.check_text("conversation_plan", "source_run_id", run)?;
    }
    ensure_live_thread(tx, &bind.thread_id)?;
    if let Some(link) = find(tx, bind.source.kind, &bind.source.source_id)? {
        return if !link.active {
            Ok(BindStaged::Nothing(nothing(PlanLinkOutcome::Released).0))
        } else if link.owner_thread_id == bind.thread_id {
            Ok(BindStaged::Nothing(
                nothing(PlanLinkOutcome::AlreadyBound {
                    plan_id: link.plan_id,
                    task_id: link.task_id,
                })
                .0,
            ))
        } else {
            Err(reject(PlanRejection::BindingConflict))
        };
    }
    let existing = plan_row(tx, &bind.thread_id)?;
    let current = existing.as_ref().map_or(0, |row| row.revision);
    let old = match &existing {
        Some(row) => load_tree(tx, row)?,
        None => PlanTree::empty(plan_id_for_thread(&bind.thread_id)),
    };
    if existing.is_none() {
        let taken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_plans WHERE plan_id = ?1)",
            [&old.plan_id],
            |row| row.get(0),
        )?;
        if taken {
            return Err(reject(PlanRejection::BindingConflict));
        }
    }
    let mut operations = Vec::new();
    let created_leaf = matches!(bind.target, PlanLinkTarget::Create { .. });
    match &bind.target {
        PlanLinkTarget::Existing { task_id } => {
            let taken = active_task_ids(tx, &old.plan_id)?;
            check_target(&old, existing.as_ref(), task_id, &taken).map_err(reject)?;
            if old.nodes[task_id].status != Some(bind.initial_status) {
                operations.push(status_update(task_id, bind.initial_status));
            }
        }
        PlanLinkTarget::Create { title } => operations.push(PlanOperation::Add {
            client_ref: LINK_REF.into(),
            parent: None,
            position: None,
            title: title.clone(),
            description: None,
            weight: None,
            status: Some(bind.initial_status),
        }),
    }
    guard_texts(&operations)?;
    let (new, applied) = if operations.is_empty() {
        (old.clone(), None)
    } else {
        let (new, applied) = old.apply(&operations, true).map_err(reject)?;
        (new, Some(applied))
    };
    let done = new.finalize().map_err(reject)?;
    let task_id = match &bind.target {
        PlanLinkTarget::Existing { task_id } => task_id.clone(),
        PlanLinkTarget::Create { .. } => applied
            .as_ref()
            .and_then(|applied| applied.created.first())
            .map(|(_, id)| id.clone())
            .ok_or_else(|| StorageError::Serialization("a linked leaf was not added".into()))?,
    };
    let now_ns = crate::db::system_time_to_ns(std::time::SystemTime::now())?;
    let link = PlanLinkOutcome::Bound {
        plan_id: new.plan_id.clone(),
        task_id: task_id.clone(),
        created: created_leaf,
    };
    let Some(applied) = applied.filter(|_| !new.same_tasks(&old)) else {
        insert(tx, bind, &new.plan_id, &task_id, now_ns)?;
        let mut unchanged = unchanged(existing.as_ref(), current, done.progress);
        unchanged.link = Some(link);
        return Ok(BindStaged::Nothing(unchanged));
    };
    let mut staged = stage_revision(
        tx,
        Revision {
            existing: existing.as_ref(),
            thread_id: &bind.thread_id,
            new: &new,
            done: &done,
            cause: PlanChangeCause::RuntimeLink,
            source_run_id: bind.source.parent_run_id.clone(),
            changes: applied.changes,
            created: if created_leaf {
                vec![(LINK_REF.to_owned(), task_id.clone())]
            } else {
                Vec::new()
            },
        },
        limits,
        accounting,
    )?;
    insert(tx, bind, &new.plan_id, &task_id, now_ns)?;
    staged.applied.link = Some(link);
    Ok(BindStaged::Revision(staged))
}

/// Creates a lane and, for a lane its lead manages, the leaf that follows it, in one
/// transaction, so no crash or fault leaves a lane without the leaf its call asked for or a
/// leaf without its lane. A named leaf that cannot be taken fails the whole call and nothing of
/// the lane is written. A leaf the call did not name is a plan matter only: when it cannot
/// be added the lane is still created and `link_error` says why. A lane of an earlier call
/// (the creation key was used) keeps what its link holds: a link that exists, ended or not,
/// is never made again, and a lane whose management relation changed since its creation (a
/// detach, a reattach) or whose lead is not the caller gets none.
pub(crate) fn create_lane_linked(
    conn: &Connection,
    new: &crate::lanes::NewLane,
    request: &crate::conversation_plan::LaneLinkRequest,
    binding: Option<&NewCloudBinding>,
    limits: &HardLimits,
    accounting: &mut EventAccounting,
) -> Result<(crate::conversation_plan::LaneLinked, u64, u64), StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let creation = crate::repo::lanes::create_in(&tx, new)?;
    // Before the leaf's savepoint and every commit below, so no path keeps one without the other.
    crate::repo::cloud_environments::bind_in(&tx, &creation, binding)?;
    let lane = &creation.lane;
    let follows = lane.policy.is_managed()
        && lane.lead_thread_id.as_deref() == Some(new.origin_thread_id.as_str())
        && crate::repo::lanes::relation_epoch(&tx, &lane.lane_id)?
            == crate::conversation_plan::LANE_OPENING_RELATION;
    if request.task_id.is_some() && !lane.policy.is_managed() {
        return Err(reject(PlanRejection::BindingConflict));
    }
    let linked = |creation, applied, link_error| crate::conversation_plan::LaneLinked {
        creation,
        applied,
        link_error,
    };
    if !follows {
        tx.commit()?;
        return Ok((linked(creation, None, None), 0, 0));
    }
    let source_id = crate::conversation_plan::lane_link_source_id(
        &lane.lane_id,
        crate::conversation_plan::LANE_OPENING_RELATION,
    );
    let bind_with = |target: PlanLinkTarget| PlanLinkBind {
        thread_id: new.origin_thread_id.clone(),
        source: crate::conversation_plan::PlanLinkSource {
            kind: PlanLinkKind::Lane,
            source_id: source_id.clone(),
            parent_run_id: request.parent_run_id.clone(),
            generation: crate::conversation_plan::LANE_OPENING_RELATION,
        },
        target,
        initial_status: PlanTaskStatus::Pending,
        stamp: 0,
    };
    let attempt = |target: PlanLinkTarget, accounting: &EventAccounting| {
        tx.execute_batch("SAVEPOINT lane_plan_link")?;
        match bind_in(&tx, &bind_with(target), limits, accounting) {
            Ok(staged) => {
                tx.execute_batch("RELEASE lane_plan_link")?;
                Ok(staged)
            }
            Err(error) => {
                tx.execute_batch("ROLLBACK TO lane_plan_link; RELEASE lane_plan_link")?;
                Err(error)
            }
        }
    };
    let result = if let Some(task_id) = &request.task_id {
        attempt(
            PlanLinkTarget::Existing {
                task_id: task_id.clone(),
            },
            accounting,
        )
    } else {
        match attempt(
            PlanLinkTarget::Create {
                title: request.title.clone(),
            },
            accounting,
        ) {
            Err(StorageError::SecretDetected { .. }) => attempt(
                PlanLinkTarget::Create {
                    title: request.fallback_title.clone(),
                },
                accounting,
            ),
            other => other,
        }
    };
    match result {
        Ok(BindStaged::Nothing(applied)) => {
            tx.commit()?;
            Ok((linked(creation, Some(applied), None), 0, 0))
        }
        Ok(BindStaged::Revision(staged)) => {
            let applied = staged.applied.clone();
            let bytes = staged.accounting.last_event_bytes;
            super::plan_gate_before_commit()?;
            tx.commit()?;
            *accounting = staged.accounting;
            super::plan_gate_after_commit()?;
            Ok((linked(creation, Some(applied), None), 1, bytes))
        }
        Err(error) if request.task_id.is_none() && is_plan_matter(&error) => {
            tx.commit()?;
            Ok((linked(creation, None, Some(error)), 0, 0))
        }
        Err(error) => Err(error),
    }
}

/// Whether a failure of binding comes from the plan's state or the text given to it, which
/// does not stop a lane that named no leaf, rather than from the database.
fn is_plan_matter(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::ConversationPlan(_)
            | StorageError::SecretDetected { .. }
            | StorageError::LimitExceeded { .. }
    )
}

/// Sets the state of the linked leaf from a source's notice.
pub(super) fn project(
    conn: &Connection,
    notice: PlanLinkProjection,
    limits: &HardLimits,
    accounting: &mut EventAccounting,
) -> Result<WriteOutcome, StorageError> {
    if let Some(run) = &notice.source_run_id {
        SecretGuard::from_env().check_text("conversation_plan", "source_run_id", run)?;
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    project_in(tx, notice, limits, accounting)
}

/// [`project`] inside a transaction the caller opened; it commits it.
fn project_in(
    tx: Transaction<'_>,
    notice: PlanLinkProjection,
    limits: &HardLimits,
    accounting: &mut EventAccounting,
) -> Result<WriteOutcome, StorageError> {
    let Some(link) = find(&tx, notice.kind, &notice.source_id)? else {
        return Ok(nothing(PlanLinkOutcome::NotLinked));
    };
    if !link.active {
        return Ok(nothing(PlanLinkOutcome::Released));
    }
    match ensure_live_thread(&tx, &link.owner_thread_id) {
        Ok(()) => {}
        Err(StorageError::Tombstoned { .. }) => {
            release_source(&tx, notice.kind, &notice.source_id)?;
            tx.commit()?;
            return Ok(nothing(PlanLinkOutcome::Released));
        }
        Err(error) => return Err(error),
    }
    if notice.generation.is_some_and(|g| g != link.generation) || notice.stamp < link.stamp {
        return Ok(nothing(PlanLinkOutcome::Stale));
    }
    let existing = plan_row(&tx, &link.owner_thread_id)?;
    let Some(row) = existing.as_ref().filter(|row| row.plan_id == link.plan_id) else {
        release_source(&tx, notice.kind, &notice.source_id)?;
        tx.commit()?;
        return Ok(nothing(PlanLinkOutcome::Released));
    };
    let old = load_tree(&tx, row)?;
    let Some(node) = old
        .nodes
        .get(&link.task_id)
        .filter(|node| node.children.is_empty())
    else {
        release_source(&tx, notice.kind, &notice.source_id)?;
        tx.commit()?;
        return Ok(nothing(PlanLinkOutcome::Released));
    };
    let ends = notice.guard == ProjectionGuard::End;
    let keeps = node.status == Some(notice.status)
        || (notice.guard == ProjectionGuard::OnlyWhileActive
            && !matches!(
                node.status,
                Some(PlanTaskStatus::Pending | PlanTaskStatus::InProgress)
            ));
    if keeps {
        raise_stamp(&tx, notice.kind, &notice.source_id, notice.stamp)?;
        if ends {
            release_source(&tx, notice.kind, &notice.source_id)?;
        }
        tx.commit()?;
        let (_, progress) = old.flatten();
        let mut applied = unchanged(existing.as_ref(), row.revision, progress);
        applied.link = Some(PlanLinkOutcome::Projected);
        return Ok((applied, 0, 0));
    }
    let (new, applied) = old
        .apply(&[status_update(&link.task_id, notice.status)], true)
        .map_err(reject)?;
    let done = new.finalize().map_err(reject)?;
    let mut staged = stage_revision(
        &tx,
        Revision {
            existing: existing.as_ref(),
            thread_id: &link.owner_thread_id,
            new: &new,
            done: &done,
            cause: PlanChangeCause::RuntimeLink,
            source_run_id: notice.source_run_id,
            changes: applied.changes,
            created: Vec::new(),
        },
        limits,
        accounting,
    )?;
    raise_stamp(&tx, notice.kind, &notice.source_id, notice.stamp)?;
    if ends {
        release_source(&tx, notice.kind, &notice.source_id)?;
    }
    staged.applied.link = Some(PlanLinkOutcome::Projected);
    commit_staged(tx, staged, accounting)
}

/// Whether `task_id` is a leaf of the plan of `thread_id` that a link could take now:
/// open, a leaf and followed by no source. Reads only; the bind checks the same again.
pub(crate) fn check_link_target(
    conn: &Connection,
    thread_id: &str,
    task_id: &str,
) -> Result<(), StorageError> {
    ensure_live_thread(conn, thread_id)?;
    let existing = plan_row(conn, thread_id)?;
    let old = match &existing {
        Some(row) => load_tree(conn, row)?,
        None => PlanTree::empty(plan_id_for_thread(thread_id)),
    };
    let taken = active_task_ids(conn, &old.plan_id)?;
    check_target(&old, existing.as_ref(), task_id, &taken).map_err(reject)
}

/// Makes the leaf of a lane's link hold the state the lane has now, from the ledger as this
/// transaction reads it. A link whose lane is no longer managed by the link's owner under
/// the relation it was made for ends here: its leaf is interrupted, a completed one included
/// (the lead no longer manages that work), and released. Nothing a caller passes decides the
/// state.
pub(super) fn sync_lane(
    conn: &Connection,
    source_id: &str,
    limits: &HardLimits,
    accounting: &mut EventAccounting,
) -> Result<WriteOutcome, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some(link) = find(&tx, PlanLinkKind::Lane, source_id)? else {
        return Ok(nothing(PlanLinkOutcome::NotLinked));
    };
    if !link.active {
        return Ok(nothing(PlanLinkOutcome::Released));
    }
    let relation = lane_relation(&tx, &link.owner_thread_id, source_id, link.generation)?;
    let lane = match (
        relation,
        crate::conversation_plan::lane_of_link_source(source_id),
    ) {
        (LaneRelation::Gone, _) | (_, None) => None,
        (_, Some(lane_id)) => crate::repo::lanes::get(&tx, lane_id)?,
    };
    let Some(lane) = lane else {
        release_source(&tx, PlanLinkKind::Lane, source_id)?;
        tx.commit()?;
        return Ok(nothing(PlanLinkOutcome::Released));
    };
    let ended = relation == LaneRelation::Ended;
    let (status, guard) = if ended {
        (PlanTaskStatus::Interrupted, ProjectionGuard::End)
    } else {
        let report = crate::repo::lanes::current_report(&tx, &lane)?;
        let close =
            crate::repo::lane_control::current_close(&tx, &lane.lane_id)?.map(|close| close.kind);
        (
            crate::conversation_plan::lane_plan_status(
                &lane,
                report.as_ref(),
                close,
                crate::repo::lanes::lane_root_ended(&tx, &lane)?,
            ),
            ProjectionGuard::Any,
        )
    };
    let notice = PlanLinkProjection {
        kind: PlanLinkKind::Lane,
        source_id: source_id.to_owned(),
        generation: Some(link.generation),
        stamp: link.stamp,
        status,
        guard,
        source_run_id: lane.root_run_id.clone(),
    };
    project_in(tx, notice, limits, accounting)
}

/// How a lane link stands against the lane's ledger, for the sync and for a plan read alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneRelation {
    /// The source does not name a lane, the owner's thread is deleted, or the lane is gone.
    Gone,
    /// The lane is not managed by the owner under the relation the link was made for.
    Ended,
    /// The owner manages the lane under that relation.
    Current,
}

pub(super) fn lane_relation_sql() -> String {
    format!(
        "SELECT policy, lead_thread_id FROM lanes WHERE lane_id = ?1 AND {}",
        crate::repo::lanes::LIVE
    )
}

/// Decides [`LaneRelation`] of the link of `source_id` owned by `owner`. Only a source that
/// names no lane, a deleted owner and a missing lane are `Gone`; a lane row or a receipt that
/// cannot be read is a decode error, and every other failure propagates, so neither ever
/// reads as a reason to release a link.
fn lane_relation(
    conn: &Connection,
    owner: &str,
    source_id: &str,
    generation: u64,
) -> Result<LaneRelation, StorageError> {
    let Some(lane_id) = crate::conversation_plan::lane_of_link_source(source_id) else {
        return Ok(LaneRelation::Gone);
    };
    match ensure_live_thread(conn, owner) {
        Ok(()) => {}
        Err(StorageError::Tombstoned { .. }) => return Ok(LaneRelation::Gone),
        Err(error) => return Err(error),
    }
    let row = conn
        .prepare_cached(&lane_relation_sql())?
        .query_row([lane_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .optional()?;
    let Some((policy, lead)) = row else {
        return Ok(LaneRelation::Gone);
    };
    let policy = event_bus::lane::LanePolicy::parse(&policy)
        .ok_or_else(|| StorageError::Serialization("unknown lane policy".into()))?;
    if !policy.is_managed() || lead.as_deref() != Some(owner) {
        return Ok(LaneRelation::Ended);
    }
    Ok(
        if crate::repo::lanes::relation_epoch(conn, lane_id)? == generation {
            LaneRelation::Current
        } else {
            LaneRelation::Ended
        },
    )
}

/// The columns [`current_link_row`] reads.
pub(super) const CURRENT_LINKS_SQL: &str = "SELECT l.source_kind, l.source_id, l.task_id, l.generation \
     FROM conversation_plan_links AS l INDEXED BY idx_conversation_plan_links_leaf \
     JOIN conversation_plan_nodes AS n ON n.plan_id = l.plan_id AND n.task_id = l.task_id \
     WHERE l.plan_id = ?1 AND l.state = 'active' AND l.owner_thread_id = ?2 \
     AND n.child_count = 0";

struct CurrentLinkRow {
    kind: PlanLinkKind,
    source_id: String,
    task_id: String,
    generation: u64,
}

/// Decodes exactly the four columns of [`CURRENT_LINKS_SQL`] (not [`link_row`], which reads
/// nine).
fn current_link_row(row: &rusqlite::Row<'_>) -> Result<CurrentLinkRow, StorageError> {
    let kind: String = row.get(0)?;
    let kind = PlanLinkKind::parse(&kind)
        .ok_or_else(|| StorageError::Serialization("unknown plan link kind".into()))?;
    let generation: i64 = row.get(3)?;
    Ok(CurrentLinkRow {
        kind,
        source_id: row.get(1)?,
        task_id: row.get(2)?,
        generation: u64::try_from(generation)
            .map_err(|_| StorageError::OutOfRange("plan link generation"))?,
    })
}

/// The leaves of the plan of `owner` that an active link of `owner` follows now, in the
/// transaction `conn` is in. A link whose row, lane or receipts cannot be read is left out
/// and counted; a link that has ended or is gone is left out without being counted. Any
/// other failure (SQL, busy, a wrong column index) fails the read.
pub(super) fn current_links_in(
    conn: &Connection,
    owner: &str,
    plan_id: &str,
) -> Result<Lenient<Vec<PlanNodeLinkRead>>, StorageError> {
    let mut skipped = Skipped::default();
    let mut statement = conn.prepare_cached(CURRENT_LINKS_SQL)?;
    let mut rows = statement.query(params![plan_id, owner])?;
    let mut links = Vec::new();
    while let Some(row) = rows.next()? {
        let Some(link) = skipped.row(current_link_row(row))? else {
            continue;
        };
        let current = match link.kind {
            PlanLinkKind::Delegate => Some(CurrentPlanLink::Delegate {
                run_id: link.source_id,
            }),
            PlanLinkKind::Lane => {
                match skipped.row(lane_relation(conn, owner, &link.source_id, link.generation))? {
                    Some(LaneRelation::Current) => {
                        crate::conversation_plan::lane_of_link_source(&link.source_id).map(|lane| {
                            CurrentPlanLink::Lane {
                                lane_id: lane.to_owned(),
                            }
                        })
                    }
                    _ => None,
                }
            }
        };
        if let Some(link_read) = current {
            links.push(PlanNodeLinkRead {
                task_id: link.task_id,
                link: link_read,
            });
        }
    }
    Ok(skipped.finish(links))
}

/// The links of the plan owned by `thread_id`, in creation order.
pub(crate) fn links_of_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<Vec<PlanLinkView>, StorageError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM conversation_plan_links WHERE owner_thread_id = ?1 \
         ORDER BY created_ns, source_id"
    ))?;
    let rows = statement
        .query_map([thread_id], link_row)?
        .map(|row| row.map(PlanLinkView::from))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The active links of one kind, in creation order.
pub(crate) fn active_links_of_kind(
    conn: &Connection,
    kind: PlanLinkKind,
) -> Result<Vec<PlanLinkView>, StorageError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM conversation_plan_links WHERE source_kind = ?1 AND state = 'active' \
         ORDER BY created_ns, source_id"
    ))?;
    let rows = statement
        .query_map([kind.as_str()], link_row)?
        .map(|row| row.map(PlanLinkView::from))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
