//! Accepting one page of the cluster's journal (ADR 0050 §3.5).
use super::*;

enum Verdict {
    Halt(&'static str, String),
}

fn page_verdict(binding: &Binding, page: &IncomingPage) -> Result<Option<Verdict>, StorageError> {
    if page.head_seq < binding.cursor {
        return Ok(Some(Verdict::Halt(
            halt::CURSOR_AHEAD,
            format!(
                "the journal ends at {} but {} was accepted",
                page.head_seq, binding.cursor
            ),
        )));
    }
    if page.head_seq < binding.head_seen {
        return Ok(Some(Verdict::Halt(
            halt::JOURNAL_REGRESSED,
            format!(
                "the journal ends at {} but it reported {} before",
                page.head_seq, binding.head_seen
            ),
        )));
    }
    if binding.cursor > 0 && page.anchor.as_ref() != binding.anchor.as_ref() {
        return Ok(Some(Verdict::Halt(
            halt::JOURNAL_DIVERGED,
            format!("the row at {} is not the one accepted", binding.cursor),
        )));
    }
    for (expected, row) in (binding.cursor + 1..).zip(&page.rows) {
        if row.seq != expected {
            return Ok(Some(Verdict::Halt(
                halt::JOURNAL_GAP,
                format!("expected row {expected}, the page has {}", row.seq),
            )));
        }
        if [
            &row.notice_id,
            &row.remote_lane_id,
            &row.local_lane_id,
            &row.kind,
        ]
        .iter()
        .any(|field| field.is_empty())
            || row.body_sha256.is_empty()
        {
            return Ok(Some(Verdict::Halt(
                halt::JOURNAL_UNREADABLE,
                format!("row {} has no readable envelope", row.seq),
            )));
        }
    }
    Ok(None)
}

fn envelope_sha(row: &IncomingRow) -> String {
    sha_hex(
        &json!([
            row.seq,
            row.notice_id,
            row.remote_lane_id,
            row.local_lane_id,
            row.kind,
            row.terminal
        ])
        .to_string(),
    )
}

/// The body is what the envelope says it is: the recorded hash, JSON, and the same kind and
/// lanes. Anything else is set aside as damaged; the envelope alone decides where it belongs.
fn body_value(row: &IncomingRow) -> Option<Value> {
    if sha_hex(&row.body_json) != row.body_sha256 {
        return None;
    }
    let value: Value = serde_json::from_str(&row.body_json).ok()?;
    let same = value.get("kind").and_then(Value::as_str) == Some(&row.kind)
        && value.get("lane_id").and_then(Value::as_str) == Some(&row.remote_lane_id)
        && value.get("local_lane_id").and_then(Value::as_str) == Some(&row.local_lane_id);
    same.then_some(value)
}

struct Target {
    lane_id: String,
    lead: String,
    remote: Option<String>,
}

fn target(
    tx: &Transaction<'_>,
    binding_id: &str,
    row: &IncomingRow,
) -> Result<Result<Target, &'static str>, StorageError> {
    let found: Option<Target> = tx
        .query_row(
            "SELECT lane_id,lead_thread_id,remote_lane_id FROM federated_lanes WHERE lane_id=?1 AND binding_id=?2",
            params![row.local_lane_id, binding_id],
            |r| {
                Ok(Target {
                    lane_id: r.get(0)?,
                    lead: r.get(1)?,
                    remote: r.get(2)?,
                })
            },
        )
        .optional()?;
    let Some(found) = found else {
        return Ok(Err("unknown_lane"));
    };
    match &found.remote {
        Some(remote) if remote != &row.remote_lane_id => Ok(Err("lane_mismatch")),
        Some(_) => Ok(Ok(found)),
        None => {
            let taken: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM federated_lanes WHERE binding_id=?1 AND remote_lane_id=?2)",
                params![binding_id, row.remote_lane_id],
                |r| r.get(0),
            )?;
            if taken {
                Ok(Err("lane_mismatch"))
            } else {
                Ok(Ok(found))
            }
        }
    }
}

fn live_leads(tx: &Transaction<'_>, binding_id: &str) -> Result<Vec<String>, StorageError> {
    let mut statement = tx.prepare(
        "SELECT DISTINCT lead_thread_id FROM federated_lanes WHERE binding_id=?1 AND state IN ('opening','open')",
    )?;
    Ok(statement
        .query_map([binding_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Everything a lane's own state takes from an accepted row. The envelope's `terminal` decides
/// the end, whether or not the body could be read.
fn apply_to_lane(
    tx: &Transaction<'_>,
    binding_id: &str,
    target: &Target,
    row: &IncomingRow,
    body: Option<&Value>,
    now: i64,
) -> Result<(), StorageError> {
    if target.remote.is_none() {
        tx.execute(
            "UPDATE federated_lanes SET remote_lane_id=?2,state=CASE state WHEN 'opening' THEN 'open' ELSE state END WHERE lane_id=?1",
            params![target.lane_id, row.remote_lane_id],
        )?;
    }
    tx.execute(
        "UPDATE federated_lanes SET activity_ns=MAX(activity_ns,?2),priority=1 WHERE lane_id=?1",
        params![target.lane_id, now],
    )?;
    if matches!(
        row.kind.as_str(),
        "question" | "user_answered" | "closed" | "ended"
    ) {
        tx.execute(
            "UPDATE federation_bindings SET questions_dirty=1 WHERE binding_id=?1",
            [binding_id],
        )?;
    }
    if let Some(body) = body {
        match row.kind.as_str() {
            "question" => note_question(tx, &target.lane_id, body, true)?,
            "user_answered" => note_question(tx, &target.lane_id, body, false)?,
            _ => {}
        }
    }
    if row.terminal {
        let state = if row.kind == "closed" {
            FedLaneState::Closed
        } else {
            FedLaneState::Ended
        };
        end_lane_in(tx, &target.lane_id, state)?;
    }
    Ok(())
}

fn note_question(
    tx: &Transaction<'_>,
    lane_id: &str,
    body: &Value,
    pending: bool,
) -> Result<(), StorageError> {
    let Some(question) = body.get("question").filter(|q| q.is_object()) else {
        return Ok(());
    };
    let (Some(id), Some(group)) = (
        question.get("id").and_then(Value::as_str),
        question.get("group_id").and_then(Value::as_str),
    ) else {
        return Ok(());
    };
    let management = question
        .get("management_revision")
        .and_then(Value::as_u64)
        .or_else(|| body.get("management_revision").and_then(Value::as_u64))
        .unwrap_or(0);
    let routing = question
        .get("routing_revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let open = pending
        && question.get("answer").is_none_or(Value::is_null)
        && !question
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    tx.execute(
        "INSERT INTO federated_questions(lane_id,question_id,group_id,management_revision,routing_revision,question_json,pending) VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(lane_id,question_id) DO UPDATE SET group_id=excluded.group_id,management_revision=excluded.management_revision,routing_revision=excluded.routing_revision,question_json=excluded.question_json,pending=excluded.pending",
        params![
            lane_id,
            id,
            group,
            to_i64(management)?,
            to_i64(routing)?,
            question.to_string(),
            i64::from(open)
        ],
    )?;
    Ok(())
}

pub(crate) fn accept_page(
    conn: &Connection,
    binding_id: &str,
    requested_cursor: u64,
    instance: &str,
    page: &IncomingPage,
    now: i64,
) -> Result<AcceptOutcome, StorageError> {
    let tx = tx(conn)?;
    let Some(current) = binding(&tx, binding_id)? else {
        return Ok(AcceptOutcome::Stale);
    };
    if current.halted.is_some()
        || current.instance_id.as_deref() != Some(instance)
        || current.cursor != requested_cursor
    {
        return Ok(AcceptOutcome::Stale);
    }
    if let Some(Verdict::Halt(reason, detail)) = page_verdict(&current, page)? {
        halt_in(&tx, binding_id, reason, &detail, now)?;
        tx.commit()?;
        return Ok(AcceptOutcome::Halted(reason.to_owned()));
    }
    let mut quarantined = 0_usize;
    for row in &page.rows {
        let envelope = envelope_sha(row);
        let by_seq: Option<(String, String, String)> = tx
            .query_row(
                "SELECT notice_id,envelope_sha,body_sha256 FROM federation_notices WHERE binding_id=?1 AND stream=?2 AND seq=?3",
                params![binding_id, instance, to_i64(row.seq)?],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let by_id: Option<i64> = tx
            .query_row(
                "SELECT seq FROM federation_notices WHERE binding_id=?1 AND stream=?2 AND notice_id=?3",
                params![binding_id, instance, row.notice_id],
                |r| r.get(0),
            )
            .optional()?;
        let same_seq = by_seq.as_ref().is_some_and(|(id, e, b)| {
            id == &row.notice_id && e == &envelope && b == &row.body_sha256
        });
        if by_seq.is_some() && !same_seq || by_id.is_some_and(|seq| to_u64(seq) != row.seq) {
            halt_in(
                &tx,
                binding_id,
                halt::JOURNAL_CONFLICT,
                &format!(
                    "row {} differs from the row accepted under its key",
                    row.seq
                ),
                now,
            )?;
            tx.commit()?;
            return Ok(AcceptOutcome::Halted(halt::JOURNAL_CONFLICT.to_owned()));
        }
        if same_seq {
            continue;
        }
        let body = body_value(row);
        let resolved = target(&tx, binding_id, row)?;
        let (lane, reason): (Option<&Target>, Option<&str>) = match (&resolved, &body) {
            (Err(why), _) => (None, Some(*why)),
            (Ok(t), None) => (Some(t), Some("body_damaged")),
            (Ok(t), Some(_)) => (Some(t), None),
        };
        tx.execute(
            "INSERT INTO federation_notices(binding_id,stream,seq,notice_id,lane_id,remote_lane_id,kind,terminal,envelope_sha,body_sha256,body_json,state,reason,destination_thread_id,notification_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                binding_id,
                instance,
                to_i64(row.seq)?,
                row.notice_id,
                lane.map(|t| t.lane_id.clone()),
                row.remote_lane_id,
                row.kind,
                i64::from(row.terminal),
                envelope,
                row.body_sha256,
                row.body_json,
                if reason.is_some() { "quarantined" } else { "accepted" },
                reason,
                lane.map(|t| t.lead.clone()),
                delivery::notification_id_of(binding_id, instance, &row.notice_id),
            ],
        )?;
        if let Some(target) = lane {
            apply_to_lane(&tx, binding_id, target, row, body.as_ref(), now)?;
        }
        match (lane, reason) {
            (Some(target), None) => delivery::reserve_in(
                &tx,
                binding_id,
                instance,
                &row.notice_id,
                &row.kind,
                Some(&target.lane_id),
                &target.lead,
            )?,
            (_, Some(why)) => {
                quarantined += 1;
                let leads = match lane {
                    Some(target) => vec![target.lead.clone()],
                    None => live_leads(&tx, binding_id)?,
                };
                for lead in leads {
                    local_notice_in(
                        &tx,
                        binding_id,
                        &lead,
                        lane.map(|t| t.lane_id.as_str()),
                        "journal_quarantined",
                        &format!("{instance}:{}", row.seq),
                        &json!({"seq": row.seq, "notice_id": row.notice_id, "notice_kind": row.kind, "reason": why, "terminal": row.terminal}),
                        now,
                    )?;
                }
            }
            (None, None) => {}
        }
    }
    let cursor = page.rows.last().map_or(current.cursor, |row| row.seq);
    let anchor = page
        .rows
        .last()
        .map(|row| (row.notice_id.clone(), row.body_sha256.clone()));
    tx.execute(
        "UPDATE federation_bindings SET cursor=?2,head_seen=MAX(head_seen,?3),anchor_notice_id=COALESCE(?4,anchor_notice_id),anchor_sha=COALESCE(?5,anchor_sha) WHERE binding_id=?1",
        params![
            binding_id,
            to_i64(cursor)?,
            to_i64(page.head_seq.max(cursor))?,
            anchor.as_ref().map(|a| a.0.clone()),
            anchor.as_ref().map(|a| a.1.clone()),
        ],
    )?;
    tx.commit()?;
    Ok(AcceptOutcome::Accepted {
        cursor,
        rows: page.rows.len(),
        quarantined,
    })
}
