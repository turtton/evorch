//! Operations the lead's core still has to send to a cluster, and what the cluster answered.
use super::*;

const OP_COLUMNS: &str =
    "id,binding_id,op_id,lane_id,kind,payload_json,request_hash,attempted,state,result_json";

fn op_from(row: &Row<'_>) -> rusqlite::Result<Outbound> {
    Ok(Outbound {
        id: row.get(0)?,
        binding_id: row.get(1)?,
        op_id: row.get(2)?,
        lane_id: row.get(3)?,
        kind: OpKind::parse(&row.get::<_, String>(4)?),
        payload_json: row.get(5)?,
        request_hash: row.get(6)?,
        attempted: row.get::<_, i64>(7)? != 0,
        state: row.get(8)?,
        result_json: row.get(9)?,
    })
}

fn op_by_id_in(
    conn: &Connection,
    binding_id: &str,
    op_id: &str,
) -> Result<Option<Outbound>, StorageError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {OP_COLUMNS} FROM federation_outbound WHERE binding_id=?1 AND op_id=?2"
            ),
            params![binding_id, op_id],
            op_from,
        )
        .optional()?)
}

pub fn outbound(
    conn: &Connection,
    binding_id: &str,
    op_id: &str,
) -> Result<Option<Outbound>, StorageError> {
    op_by_id_in(conn, binding_id, op_id)
}

fn queue_room(conn: &Connection, binding_id: &str) -> Result<(), StorageError> {
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM federation_outbound WHERE binding_id=?1 AND state='pending'",
        [binding_id],
        |r| r.get(0),
    )?;
    if usize::try_from(pending).unwrap_or(usize::MAX) >= OUTBOUND_QUEUE_MAX {
        return Err(reject("federation_queue_full"));
    }
    Ok(())
}

fn insert_op(tx: &Transaction<'_>, binding_id: &str, op: &NewOutbound) -> Result<(), StorageError> {
    tx.execute(
        "INSERT INTO federation_outbound(binding_id,op_id,lane_id,kind,payload_json,request_hash,created_at_ns) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            binding_id,
            op.op_id,
            op.lane_id,
            op.kind.as_str(),
            op.payload_json,
            op.request_hash,
            op.at_ns
        ],
    )?;
    Ok(())
}

/// The lead's first request for a lane: the intent and its open operation are one commit. A
/// second request with the same key returns the stored lane, never another one.
pub fn open_intent(conn: &Connection, new: &NewFedLane) -> Result<(FedLane, bool), StorageError> {
    let tx = tx(conn)?;
    if let Some(existing) = lane_by_key(&tx, &new.lead_thread_id, &new.creation_key)? {
        if existing.request_hash != new.request_hash {
            return Err(reject("lane_conflict"));
        }
        return Ok((existing, false));
    }
    let bound = binding(&tx, &new.binding_id)?.ok_or_else(|| reject("unknown_binding"))?;
    if bound.halted.is_some() {
        return Err(reject("binding_halted"));
    }
    queue_room(&tx, &new.binding_id)?;
    tx.execute(
        "INSERT INTO federated_lanes(lane_id,lead_thread_id,creation_key,request_hash,binding_id,remote_project_id,policy,objective_preview,state,activity_ns,created_at_ns) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'opening',?9,?9)",
        params![
            new.lane_id,
            new.lead_thread_id,
            new.creation_key,
            new.request_hash,
            new.binding_id,
            new.remote_project_id,
            new.policy,
            new.objective_preview,
            new.at_ns
        ],
    )?;
    insert_op(
        &tx,
        &new.binding_id,
        &NewOutbound {
            op_id: format!("open-{}", new.lane_id),
            lane_id: new.lane_id.clone(),
            kind: OpKind::Open,
            payload_json: new.open_payload_json.clone(),
            request_hash: new.request_hash.clone(),
            at_ns: new.at_ns,
        },
    )?;
    let lane = lane_by_id(&tx, &new.lane_id)?.ok_or_else(|| reject("unknown_lane"))?;
    tx.commit()?;
    Ok((lane, true))
}

/// Queue an operation for a lane. The same operation id with the same request returns the
/// stored one and takes no slot; another request under it is refused.
pub fn enqueue(
    conn: &Connection,
    lane_id: &str,
    op: &NewOutbound,
) -> Result<(Outbound, bool), StorageError> {
    let tx = tx(conn)?;
    let lane = lane_by_id(&tx, lane_id)?.ok_or_else(|| reject("unknown_lane"))?;
    if let Some(existing) = op_by_id_in(&tx, &lane.binding_id, &op.op_id)? {
        if existing.request_hash != op.request_hash || existing.lane_id != lane_id {
            return Err(reject("op_id_conflict"));
        }
        return Ok((existing, false));
    }
    match lane.state {
        FedLaneState::Opening | FedLaneState::Open => {}
        FedLaneState::OpenFailed => return Err(reject("lane_open_failed")),
        _ => return Err(reject("federation_ended")),
    }
    let bound = binding(&tx, &lane.binding_id)?.ok_or_else(|| reject("unknown_binding"))?;
    if bound.halted.is_some() {
        return Err(reject("binding_halted"));
    }
    queue_room(&tx, &lane.binding_id)?;
    insert_op(&tx, &lane.binding_id, op)?;
    let stored =
        op_by_id_in(&tx, &lane.binding_id, &op.op_id)?.ok_or_else(|| reject("unknown_op"))?;
    tx.commit()?;
    Ok((stored, true))
}

/// The next operation of each lane that has one waiting, oldest lane first. A lane's later
/// operations wait for its earlier ones.
pub fn next_ops(
    conn: &Connection,
    binding_id: &str,
    max: usize,
) -> Result<Vec<Outbound>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {OP_COLUMNS} FROM federation_outbound o WHERE o.binding_id=?1 AND o.state='pending'
           AND o.id=(SELECT MIN(p.id) FROM federation_outbound p WHERE p.lane_id=o.lane_id AND p.state='pending')
           AND EXISTS(SELECT 1 FROM federation_bindings b WHERE b.binding_id=o.binding_id AND b.halted_reason IS NULL)
         ORDER BY o.id LIMIT ?2"
    ))?;
    Ok(statement
        .query_map(
            params![binding_id, i64::try_from(max).unwrap_or(i64::MAX)],
            op_from,
        )?
        .collect::<Result<_, _>>()?)
}

/// Record that the operation is about to leave. Only a binding that is not halted may send, and
/// a halt after this point shows the operation as `unknown`.
pub fn mark_attempted(conn: &Connection, id: i64) -> Result<bool, StorageError> {
    let tx = tx(conn)?;
    let changed = tx.execute(
        "UPDATE federation_outbound SET attempted=1 WHERE id=?1 AND state='pending' AND EXISTS(SELECT 1 FROM federation_bindings b WHERE b.binding_id=federation_outbound.binding_id AND b.halted_reason IS NULL)",
        [id],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

/// The cluster answered an operation. The answer is final for the operation: it is done or it
/// was refused, and a refusal tells the lead with the lane's current values.
pub fn apply_answer(
    conn: &Connection,
    id: i64,
    answer: &OpAnswer,
    now: i64,
) -> Result<(), StorageError> {
    let tx = tx(conn)?;
    let Some(op) = tx
        .query_row(
            &format!("SELECT {OP_COLUMNS} FROM federation_outbound WHERE id=?1"),
            [id],
            op_from,
        )
        .optional()?
    else {
        return Ok(());
    };
    if op.state != "pending" {
        return Ok(());
    }
    let lane = lane_by_id(&tx, &op.lane_id)?.ok_or_else(|| reject("unknown_lane"))?;
    let body: Value = serde_json::from_str(&answer.body_json).unwrap_or(Value::Null);
    let result = json!({"applied": answer.applied, "code": answer.code, "body": body}).to_string();
    if answer.applied {
        tx.execute(
            "UPDATE federation_outbound SET state='done',result_json=?2 WHERE id=?1",
            params![id, result],
        )?;
        match op.kind {
            OpKind::Open => {
                let remote = body.get("remote_lane_id").and_then(Value::as_str);
                match (remote, &lane.remote_lane_id) {
                    (Some(remote), None) => {
                        tx.execute(
                            "UPDATE federated_lanes SET remote_lane_id=?2,state=CASE state WHEN 'opening' THEN 'open' ELSE state END,priority=1 WHERE lane_id=?1",
                            params![lane.lane_id, remote],
                        )?;
                    }
                    (Some(remote), Some(known)) if remote != known => {
                        halt_in(
                            &tx,
                            &lane.binding_id,
                            halt::JOURNAL_CONFLICT,
                            &format!(
                                "lane {} was opened as {remote} but is known as {known}",
                                lane.lane_id
                            ),
                            now,
                        )?;
                    }
                    _ => {
                        tx.execute(
                            "UPDATE federated_lanes SET state=CASE state WHEN 'opening' THEN 'open' ELSE state END WHERE lane_id=?1",
                            [&lane.lane_id],
                        )?;
                    }
                }
            }
            OpKind::Answer => {
                if let Some(ids) = body.get("question_ids").and_then(Value::as_array) {
                    for question in ids.iter().filter_map(Value::as_str) {
                        tx.execute(
                            "UPDATE federated_questions SET pending=0 WHERE lane_id=?1 AND question_id=?2",
                            params![lane.lane_id, question],
                        )?;
                    }
                }
            }
            OpKind::Send | OpKind::Close => {}
        }
    } else {
        tx.execute(
            "UPDATE federation_outbound SET state='rejected',result_json=?2 WHERE id=?1",
            params![id, result],
        )?;
        if let Some(current) = body
            .get("current")
            .and_then(|c| c.get("state"))
            .filter(|s| s.is_object())
        {
            tx.execute(
                "UPDATE federated_lanes SET current_json=?2,priority=1 WHERE lane_id=?1",
                params![lane.lane_id, current.to_string()],
            )?;
        }
        if op.kind == OpKind::Open && !lane.state.is_terminal() {
            tx.execute(
                "UPDATE federated_lanes SET state='open_failed' WHERE lane_id=?1",
                [&lane.lane_id],
            )?;
            tx.execute(
                "UPDATE federation_outbound SET state='rejected',result_json='{\"code\":\"lane_open_failed\"}' WHERE lane_id=?1 AND state='pending'",
                [&lane.lane_id],
            )?;
        }
        local_notice_in(
            &tx,
            &lane.binding_id,
            &lane.lead_thread_id,
            Some(&lane.lane_id),
            "op_rejected",
            &op.op_id,
            &json!({"op_id": op.op_id, "operation": op.kind.as_str(), "code": answer.code, "current": body.get("current")}),
            now,
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The lead of every lane on a binding, once each.
pub fn note_link_event(
    conn: &Connection,
    binding_id: &str,
    kind: &str,
    key: &str,
    detail: &Value,
    now: i64,
) -> Result<(), StorageError> {
    let tx = tx(conn)?;
    let leads = {
        let mut statement = tx.prepare(
            "SELECT DISTINCT lead_thread_id FROM federated_lanes WHERE binding_id=?1 AND state IN ('opening','open')",
        )?;
        statement
            .query_map([binding_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for lead in leads {
        local_notice_in(&tx, binding_id, &lead, None, kind, key, detail, now)?;
    }
    tx.commit()?;
    Ok(())
}
