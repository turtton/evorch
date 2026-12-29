use super::*;
use event_bus::UserQuestion;

/// Hands one whole group of a direct child's questions from the lane root to the lead.
///
/// Every member is checked and re-routed in one transaction, so a group is never split
/// between the root and the lead. Question IDs, requester and inheritance do not
/// change; only the responder does.
pub(crate) fn forward(
    conn: &Connection,
    r: ForwardLaneGroup,
) -> Result<Vec<QuestionRouting>, StorageError> {
    id(&r.caller_root)?;
    id(&r.group_id)?;
    id(&r.operation_id)?;
    let tx = tx(conn)?;
    let current = crate::repo::lanes::get_by_thread(
        &tx,
        &tx.query_row(
            "SELECT thread_id FROM lanes WHERE root_run_id=?1",
            [&r.caller_root],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| err(LaneOperationError::OwnershipLost))?,
    )?
    .ok_or_else(|| err(LaneOperationError::OwnershipLost))?;
    let l = managed(&tx, &current.lane_id, r.expected_management_revision, None)?;
    // A lead manages the lane under Attached and Summary alike.
    if !l.policy.is_managed() {
        return Err(err(LaneOperationError::NotAttached));
    }
    if l.root_run_id.as_deref() != Some(&r.caller_root)
        || l.generation != r.expected_lane_generation
    {
        return Err(err(LaneOperationError::OwnershipLost));
    }
    let request = json(&(
        &r.group_id,
        r.expected_lane_generation,
        r.expected_management_revision,
    ))?;
    let members = crate::repo::user_questions::group_members(&tx, &r.group_id)?
        .ok_or_else(|| err(LaneOperationError::InvalidInput))?;
    // Terminality is checked before the receipt: a retry of an old operation must not
    // be read as success for a group that has since been cancelled.
    if members.iter().any(|q| q.cancelled) {
        return Err(StorageError::QuestionCancelled);
    }
    let old:Option<(String,String)>=tx.query_row("SELECT request_json,result_json FROM lane_forward_receipts WHERE caller_root=?1 AND operation_id=?2",params![r.caller_root,r.operation_id],|row|Ok((row.get(0)?,row.get(1)?))).optional()?;
    if let Some((previous, result)) = old {
        if previous != request {
            return Err(err(LaneOperationError::OperationReused));
        }
        // Returning a historical receipt does not restore an old Lead route.
        return parse(&result);
    }
    if members.iter().any(|q| q.answer.is_some()) {
        return Err(err(LaneOperationError::AlreadyAnswered));
    }
    let lead = crate::repo::federation::answering_lead(&tx, &l)?
        .ok_or_else(|| err(LaneOperationError::NotAttached))?;
    let mut routes = Vec::with_capacity(members.len());
    let mut named = Vec::with_capacity(members.len());
    for mut q in members {
        let owned:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM run_contexts WHERE run_id=?1 AND parent_run_id=?2 AND run_id NOT IN (SELECT run_id FROM run_tombstones))",params![q.run_id,r.caller_root],|row|row.get(0))?;
        if !owned || q.root_run_id != r.caller_root {
            return Err(err(LaneOperationError::OwnershipLost));
        }
        if crate::repo::lane_delivery::routing(&tx, &q.id)?.is_some() {
            return Err(err(LaneOperationError::StaleRouting));
        }
        let route = QuestionRouting {
            question_id: q.id.clone(),
            lane_id: l.lane_id.clone(),
            requester: QuestionRequester {
                run_id: q.run_id.clone(),
                root_run_id: q.root_run_id.clone(),
                thread_id: l.thread_id.clone(),
            },
            responder: QuestionResponder::Lead {
                thread_id: lead.clone(),
            },
            management_revision: l.management_revision,
            routing_revision: 1,
            routed_by_lead: false,
            lead_note: None,
        };
        q.responder = Some(route.responder.clone());
        q.routing_revision = 1;
        q.management_revision = Some(l.management_revision);
        // JSON escaping must not make the question impossible to list.
        let projection = UserQuestion {
            recipient_run_ids: vec![],
            ..q.clone()
        };
        if json(&projection)?.len() > crate::lane_delivery::LANE_QUESTIONS_PAGE_BYTES - 1024 {
            return Err(err(LaneOperationError::InvalidInput));
        }
        tx.execute("INSERT INTO lane_question_routes(question_id,lane_id,requester_run_id,requester_root_run_id,requester_thread_id,responder_thread_id,management_revision,routing_revision,payload) VALUES (?1,?2,?3,?4,?5,?6,?7,1,?8)",params![q.id,l.lane_id,q.run_id,q.root_run_id,l.thread_id,lead,l.management_revision,bounded(&route,4096)?])?;
        tx.execute(
            "UPDATE user_questions SET payload=?2 WHERE id=?1 AND answered=0 AND cancelled=0",
            params![q.id, json(&q)?],
        )?;
        named.push((q.id, q.group_index));
        routes.push(route);
    }
    let named: Vec<_> = named
        .iter()
        .map(|(question_id, index)| (question_id.as_str(), *index))
        .collect();
    crate::repo::lane_delivery::enqueue_question_group(
        &tx,
        &LaneNotification {
            notification_id: String::new(),
            lane_id: l.lane_id.clone(),
            management_revision: l.management_revision,
            source_thread_id: l.thread_id.clone(),
            destination_thread_id: lead.clone(),
            kind: LaneNotificationKind::Question {
                question_id: String::new(),
                routing_revision: 1,
            },
            report_seq: None,
            created_at_ns: r.at_ns,
        },
        &named,
    )?;
    tx.execute("INSERT INTO lane_forward_receipts(caller_root,operation_id,lane_id,question_id,request_json,result_json) VALUES (?1,?2,?3,?4,?5,?6)",params![r.caller_root,r.operation_id,l.lane_id,routes[0].question_id,request,json(&routes)?])?;
    tx.commit()?;
    Ok(routes)
}
