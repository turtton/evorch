//! The lead's view of lanes opened on a cluster: their intents, current values, questions.
use super::*;

const LANE_COLUMNS: &str = "lane_id,lead_thread_id,creation_key,request_hash,binding_id,remote_project_id,policy,objective_preview,remote_lane_id,state,current_json,activity_ns,created_at_ns";

fn lane_from(row: &Row<'_>) -> rusqlite::Result<FedLane> {
    let current: Option<String> = row.get(10)?;
    Ok(FedLane {
        lane_id: row.get(0)?,
        lead_thread_id: row.get(1)?,
        creation_key: row.get(2)?,
        request_hash: row.get(3)?,
        binding_id: row.get(4)?,
        remote_project_id: row.get(5)?,
        policy: row.get(6)?,
        objective_preview: row.get(7)?,
        remote_lane_id: row.get(8)?,
        state: FedLaneState::parse(&row.get::<_, String>(9)?),
        current: current.and_then(|text| serde_json::from_str(&text).ok()),
        activity_ns: row.get(11)?,
        created_at_ns: row.get(12)?,
    })
}

pub fn lane_by_id(conn: &Connection, lane_id: &str) -> Result<Option<FedLane>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {LANE_COLUMNS} FROM federated_lanes WHERE lane_id=?1"),
            [lane_id],
            lane_from,
        )
        .optional()?)
}

pub fn lane_by_key(
    conn: &Connection,
    lead: &str,
    creation_key: &str,
) -> Result<Option<FedLane>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {LANE_COLUMNS} FROM federated_lanes WHERE lead_thread_id=?1 AND creation_key=?2"),
            params![lead, creation_key],
            lane_from,
        )
        .optional()?)
}

pub fn lane_by_remote(
    conn: &Connection,
    binding_id: &str,
    remote_lane_id: &str,
) -> Result<Option<FedLane>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {LANE_COLUMNS} FROM federated_lanes WHERE binding_id=?1 AND remote_lane_id=?2"),
            params![binding_id, remote_lane_id],
            lane_from,
        )
        .optional()?)
}

/// A lane's relationship ends: the lane is terminal, what it was still to send is rejected and
/// its questions leave the lead (the cluster hands them to its own users).
pub(crate) fn end_lane_in(
    tx: &Transaction<'_>,
    lane_id: &str,
    state: FedLaneState,
) -> Result<(), StorageError> {
    let changed = tx.execute(
        "UPDATE federated_lanes SET state=?2,priority=1 WHERE lane_id=?1 AND state IN ('opening','open')",
        params![lane_id, state.as_str()],
    )?;
    if changed == 0 {
        return Ok(());
    }
    tx.execute(
        "UPDATE federation_outbound SET state='rejected',result_json='{\"code\":\"federation_ended\"}' WHERE lane_id=?1 AND state='pending' AND attempted=0",
        [lane_id],
    )?;
    tx.execute(
        "UPDATE federated_questions SET pending=0 WHERE lane_id=?1",
        [lane_id],
    )?;
    Ok(())
}

/// The lanes of a lead that may appear in a listing, newest activity first.
pub fn lanes_for_listing(
    conn: &Connection,
    lead: &str,
    policy: Option<&str>,
    include_closed: bool,
) -> Result<Vec<FedLane>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {LANE_COLUMNS} FROM federated_lanes WHERE lead_thread_id=?1 AND (?2 IS NULL OR policy=?2) AND (?3 OR state IN ('opening','open')) ORDER BY activity_ns DESC, lane_id"
    ))?;
    Ok(statement
        .query_map(params![lead, policy, include_closed], lane_from)?
        .collect::<Result<Vec<_>, _>>()?)
}

pub fn live_lanes_of_lead(conn: &Connection, lead: &str) -> Result<Vec<FedLane>, StorageError> {
    lanes_for_listing(conn, lead, None, false)
}

/// What the lead is told about a lane's link, so a stopped or backed-up link is never invisible.
pub fn execution(conn: &Connection, lane: &FedLane) -> Result<Execution, StorageError> {
    let count = |sql: &str| -> Result<u64, StorageError> {
        Ok(to_u64(conn.query_row(sql, [&lane.lane_id], |r| r.get(0))?))
    };
    let waiting =
        count("SELECT COUNT(*) FROM federation_outbound WHERE lane_id=?1 AND state='pending'")?;
    let unknown_ops =
        count("SELECT COUNT(*) FROM federation_outbound WHERE lane_id=?1 AND state='unknown'")?;
    let quarantined =
        count("SELECT COUNT(*) FROM federation_notices WHERE lane_id=?1 AND state='quarantined'")?;
    let (cluster, halted): (String, Option<(String, Option<String>)>) = conn.query_row(
        "SELECT cluster,halted_reason,halted_detail FROM federation_bindings WHERE binding_id=?1",
        [&lane.binding_id],
        |r| {
            let reason: Option<String> = r.get(1)?;
            Ok((
                r.get(0)?,
                reason.map(|reason| (reason, r.get(2).ok().flatten())),
            ))
        },
    )?;
    // A stopped binding sends nothing again: what is left waiting never left and will not.
    let stopped = halted.is_some();
    Ok(Execution {
        cluster,
        state: lane.state.as_str().to_owned(),
        pending_ops: if stopped { 0 } else { waiting },
        not_sent_ops: if stopped { waiting } else { 0 },
        unknown_ops,
        halted: halted.as_ref().map(|h| h.0.clone()),
        halted_detail: halted.and_then(|h| h.1),
        quarantined,
    })
}

/// The cluster's own answer to a status read, replacing what was kept. A lane that has ended
/// stays ended; the read only says whether the journal still holds a record to fetch.
pub fn apply_states(
    conn: &Connection,
    binding_id: &str,
    instance: &str,
    head_seq: u64,
    views: &[StateView],
    unknown: &[String],
    now: i64,
) -> Result<bool, StorageError> {
    let tx = tx(conn)?;
    let Some(current) = binding(&tx, binding_id)? else {
        return Ok(false);
    };
    if current.halted.is_some() || current.instance_id.as_deref() != Some(instance) {
        return Ok(false);
    }
    for view in views {
        let Some(lane) = lane_by_remote(&tx, binding_id, &view.remote_lane_id)? else {
            continue;
        };
        tx.execute(
            "UPDATE federated_lanes SET current_json=?2,states_read_ns=?3,priority=0 WHERE lane_id=?1",
            params![lane.lane_id, view.state_json, now],
        )?;
        // The cluster is where a lane's policy is changed; what is shown and filtered on follows
        // it, and a listing already frozen under the old one is dropped with the change.
        let policy = serde_json::from_str::<Value>(&view.state_json)
            .ok()
            .and_then(|v| v.get("policy").and_then(Value::as_str).map(str::to_owned))
            .filter(|p| matches!(p.as_str(), "attached" | "summary"));
        if let Some(policy) = policy
            && policy != lane.policy
        {
            tx.execute(
                "UPDATE federated_lanes SET policy=?2 WHERE lane_id=?1",
                params![lane.lane_id, policy],
            )?;
            tx.execute(
                "DELETE FROM lane_list_snapshots WHERE lead_thread_id=?1",
                [&lane.lead_thread_id],
            )?;
        }
        let reported = serde_json::from_str::<Value>(&view.state_json)
            .ok()
            .and_then(|v| v.get("pending_lead_questions").and_then(Value::as_u64))
            .unwrap_or(0);
        let held: i64 = tx.query_row(
            "SELECT COUNT(*) FROM federated_questions WHERE lane_id=?1 AND pending=1",
            [&lane.lane_id],
            |r| r.get(0),
        )?;
        if reported != to_u64(held) && !view.ended {
            tx.execute(
                "UPDATE federation_bindings SET questions_dirty=1 WHERE binding_id=?1",
                [binding_id],
            )?;
        }
    }
    for remote in unknown {
        tx.execute(
            "UPDATE federated_lanes SET states_read_ns=?3,priority=0 WHERE binding_id=?1 AND remote_lane_id=?2",
            params![binding_id, remote, now],
        )?;
    }
    tx.execute(
        "UPDATE federation_bindings SET head_seen=MAX(head_seen,?2) WHERE binding_id=?1",
        params![binding_id, to_i64(head_seq)?],
    )?;
    tx.commit()?;
    Ok(true)
}

/// Whose current values to read next: lanes with news first, then the one read longest ago.
pub fn states_targets(
    conn: &Connection,
    binding_id: &str,
    max: usize,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT remote_lane_id FROM federated_lanes WHERE binding_id=?1 AND state='open' AND remote_lane_id IS NOT NULL ORDER BY priority DESC, states_read_ns, lane_id LIMIT ?2",
    )?;
    Ok(statement
        .query_map(
            params![binding_id, i64::try_from(max).unwrap_or(i64::MAX)],
            |r| r.get(0),
        )?
        .collect::<Result<_, _>>()?)
}

/// The cluster's full list of unanswered lead questions replaces what was kept for the binding.
pub fn reconcile_questions(
    conn: &Connection,
    binding_id: &str,
    instance: &str,
    questions: &[QuestionRead],
) -> Result<bool, StorageError> {
    let tx = tx(conn)?;
    let Some(current) = binding(&tx, binding_id)? else {
        return Ok(false);
    };
    if current.halted.is_some() || current.instance_id.as_deref() != Some(instance) {
        return Ok(false);
    }
    tx.execute(
        "UPDATE federated_questions SET pending=0 WHERE pending=1 AND lane_id IN (SELECT lane_id FROM federated_lanes WHERE binding_id=?1)",
        [binding_id],
    )?;
    for question in questions {
        let value: Value = match serde_json::from_str(&question.question_json) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let open = value.get("answer").is_none_or(Value::is_null)
            && !value
                .get("cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let routing = value
            .get("routing_revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let management = value.get("management_revision").and_then(Value::as_u64);
        tx.execute(
            "UPDATE federated_questions SET pending=?3,routing_revision=?4,management_revision=COALESCE(?5,management_revision),question_json=?6 WHERE question_id=?2 AND lane_id IN (SELECT lane_id FROM federated_lanes WHERE binding_id=?1)",
            params![
                binding_id,
                question.question_id,
                i64::from(open),
                to_i64(routing)?,
                management.map(to_i64).transpose()?,
                question.question_json
            ],
        )?;
    }
    tx.execute(
        "UPDATE federation_bindings SET questions_dirty=0 WHERE binding_id=?1",
        [binding_id],
    )?;
    tx.commit()?;
    Ok(true)
}

/// Unanswered questions of the lead's federated lanes, after `after`, bounded by count and bytes.
pub fn pending_questions(
    conn: &Connection,
    lead: &str,
    after: Option<&str>,
    limit: usize,
    max_bytes: usize,
    force_first: bool,
) -> Result<(Vec<Value>, Option<String>), StorageError> {
    let mut statement = conn.prepare(
        "SELECT q.question_id,q.question_json FROM federated_questions q JOIN federated_lanes l ON l.lane_id=q.lane_id WHERE l.lead_thread_id=?1 AND q.pending=1 AND l.state IN ('opening','open') AND q.question_id>?2 ORDER BY q.question_id",
    )?;
    let rows = statement
        .query_map(params![lead, after.unwrap_or("")], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut items = Vec::new();
    let mut bytes = 0_usize;
    let mut last = None;
    let mut more = false;
    for (id, text) in rows {
        let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        value["lane_id"] = json!(lane_of_question(conn, lead, &id)?);
        let size = value.to_string().len();
        if items.len() >= limit || (bytes + size > max_bytes && (!items.is_empty() || !force_first))
        {
            more = true;
            break;
        }
        bytes += size;
        last = Some(id);
        items.push(value);
    }
    // Nothing fitting is not the end: the next page starts where this one did.
    Ok((
        items,
        more.then(|| last.unwrap_or_else(|| after.unwrap_or("").to_owned())),
    ))
}

fn lane_of_question(
    conn: &Connection,
    lead: &str,
    question_id: &str,
) -> Result<Option<String>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT q.lane_id FROM federated_questions q JOIN federated_lanes l ON l.lane_id=q.lane_id WHERE l.lead_thread_id=?1 AND q.question_id=?2",
            params![lead, question_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// A question group of the lead, whole: its lane and every question the lead holds for it.
pub fn question_group(
    conn: &Connection,
    lead: &str,
    group_id: &str,
) -> Result<Option<QuestionGroup>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT q.lane_id,q.question_id,q.question_json FROM federated_questions q JOIN federated_lanes l ON l.lane_id=q.lane_id WHERE l.lead_thread_id=?1 AND q.group_id=?2 AND q.pending=1 ORDER BY q.question_id",
    )?;
    let rows = statement
        .query_map(params![lead, group_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let Some((lane_id, _, _)) = rows.first() else {
        return Ok(None);
    };
    let Some(lane) = lane_by_id(conn, lane_id)? else {
        return Ok(None);
    };
    let members = rows
        .into_iter()
        .filter(|(l, _, _)| l == &lane.lane_id)
        .filter_map(|(_, id, text)| serde_json::from_str(&text).ok().map(|v| (id, v)))
        .collect();
    Ok(Some((lane, members)))
}

/// The lane of a lead's operation, found by its operation id alone: a retry of a request that
/// was queued earlier is the same operation even after the cluster has answered it.
pub fn lane_of_operation(
    conn: &Connection,
    lead: &str,
    op_id: &str,
) -> Result<Option<FedLane>, StorageError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {} FROM federated_lanes l WHERE l.lead_thread_id=?1 AND EXISTS(SELECT 1 FROM federation_outbound o WHERE o.lane_id=l.lane_id AND o.op_id=?2 AND o.kind='answer')",
                LANE_COLUMNS
                    .split(',')
                    .map(|c| format!("l.{c}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            params![lead, op_id],
            lane_from,
        )
        .optional()?)
}
