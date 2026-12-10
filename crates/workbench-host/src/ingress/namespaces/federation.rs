//! Federation namespace adapter (ADR 0050): a peer core's relay operates this core's lanes. Each
//! handler checks `federation.accept_peers` again, so a core that does not accept peers answers
//! `federation_disabled` whatever was negotiated. The work is the runtime's; this only resolves
//! the project, fingerprints the request for the receipt and translates the answer.
use sha2::{Digest, Sha256};
use storage::federation::{
    FederatedAnswer, FederatedClose, FederatedDecision, FederatedInstruction, OpContext, OpOutcome,
};
use workbench_protocol::commands::{CommandReply, CommandResult};
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::federation::{
    AnswerDecision, FederationOpResult, JournalAnchor, JournalPage, JournalRow, LaneStateView,
    LaneStatesPage, LeadQuestionsPage, PeerRegistered,
};
use workbench_protocol::namespaces::{
    FederationCommand, FederationQuery, FederationReply, FederationResult,
};
use workbench_protocol::queries::QueryReply;

use crate::ingress::CommandHost;

fn failure(code: &str) -> WorkbenchError {
    let class = match code {
        "federation_disabled" => ErrorCode::PermissionDenied,
        "instance_mismatch" | "unknown_peer" | "cursor_ahead" | "stale_cursor" => {
            ErrorCode::Conflict
        }
        "storage_unavailable" => ErrorCode::StorageUnavailable,
        "restart_busy" => ErrorCode::Busy,
        _ => ErrorCode::InvalidRequest,
    };
    WorkbenchError::new(class, code, RetryAdvice::Never)
}

fn from_lane(error: runtime::lanes::LaneError) -> WorkbenchError {
    failure(error.code)
}

fn hash(parts: &impl serde::Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_string(parts).unwrap_or_default().as_bytes())
    )
}

fn now_ns() -> i64 {
    storage::system_time_to_ns(std::time::SystemTime::now()).unwrap_or(0)
}

fn op_reply(outcome: OpOutcome) -> CommandReply {
    CommandReply::with_result(CommandResult::Federation(FederationResult::Op(
        FederationOpResult {
            applied: outcome.applied,
            code: outcome.code,
            body_json: outcome.body_json,
        },
    )))
}

fn refused(code: &str) -> CommandReply {
    op_reply(OpOutcome {
        applied: false,
        code: code.to_owned(),
        body_json: "{}".into(),
        replayed: false,
    })
}

fn anchor(a: storage::federation::JournalAnchor) -> JournalAnchor {
    JournalAnchor {
        seq: a.seq,
        notice_id: a.notice_id,
        body_sha256: a.body_sha256,
    }
}

impl CommandHost {
    pub fn federation_accepts(&self) -> bool {
        self.federation
    }

    fn require_federation(&self) -> Result<(), WorkbenchError> {
        if self.federation_accepts() {
            Ok(())
        } else {
            Err(failure("federation_disabled"))
        }
    }

    pub(in crate::ingress) fn federation_command(
        &mut self,
        command: FederationCommand,
        _restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        self.require_federation()?;
        let runtime = self.service().runtime().clone();
        let at_ns = now_ns();
        match command {
            FederationCommand::RegisterPeer(register) => {
                let registered = runtime
                    .federation_register_peer(&register.peer_id)
                    .map_err(from_lane)?;
                Ok(CommandReply::with_result(CommandResult::Federation(
                    FederationResult::Registered(PeerRegistered {
                        instance_id: registered.instance_id,
                        head_seq: registered.head_seq,
                        anchor: registered.anchor.map(anchor),
                    }),
                )))
            }
            FederationCommand::OpenRemoteLane(open) => {
                let brief: event_bus::LaneBrief = match serde_json::from_str(&open.brief_json) {
                    Ok(brief) => brief,
                    Err(_) => return Ok(refused("invalid_brief")),
                };
                runtime
                    .federation_fence(&open.peer_id, &open.expected_instance)
                    .map_err(from_lane)?;
                let root = ProjectId::new(&open.remote_project_id)
                    .ok()
                    .and_then(|id| self.projects.root_of(&id));
                let Some(root) = root else {
                    return Ok(refused("project_unknown"));
                };
                let context = OpContext {
                    request_hash: hash(&(
                        "open_lane",
                        &open.local_lane_id,
                        &open.remote_project_id,
                        &open.brief_json,
                    )),
                    peer_id: open.peer_id,
                    expected_instance: open.expected_instance,
                    op_id: open.op_id,
                    at_ns,
                };
                runtime
                    .federation_open_lane(runtime::lanes::FederationOpenRequest {
                        context,
                        local_lane_id: open.local_lane_id,
                        project_id: open.remote_project_id,
                        project_root: root,
                        brief,
                    })
                    .map(op_reply)
                    .map_err(from_lane)
            }
            FederationCommand::SendRemoteInstruction(send) => runtime
                .federation_send_instruction(FederatedInstruction {
                    context: OpContext {
                        request_hash: hash(&(
                            "send_instruction",
                            &send.remote_lane_id,
                            send.expected_management_revision,
                            send.expected_brief_revision,
                            &send.message,
                        )),
                        peer_id: send.peer_id,
                        expected_instance: send.expected_instance,
                        op_id: send.op_id,
                        at_ns,
                    },
                    remote_lane_id: send.remote_lane_id,
                    expected_management_revision: send.expected_management_revision,
                    expected_brief_revision: send.expected_brief_revision,
                    message: send.message,
                })
                .map(op_reply)
                .map_err(from_lane),
            FederationCommand::CloseRemoteLane(close) => runtime
                .federation_close_lane(FederatedClose {
                    context: OpContext {
                        request_hash: hash(&(
                            "close_lane",
                            &close.remote_lane_id,
                            close.ready_seq,
                            close.expected_management_revision,
                            close.expected_request_revision,
                            &close.note,
                        )),
                        peer_id: close.peer_id,
                        expected_instance: close.expected_instance,
                        op_id: close.op_id,
                        at_ns,
                    },
                    remote_lane_id: close.remote_lane_id,
                    ready_seq: close.ready_seq,
                    expected_management_revision: close.expected_management_revision,
                    expected_request_revision: close.expected_request_revision,
                    note: close.note,
                })
                .map(op_reply)
                .map_err(from_lane),
            FederationCommand::AnswerRemoteGroup(answer) => {
                let decision = match &answer.decision {
                    AnswerDecision::Answer { answers } => FederatedDecision::Answer(
                        answers
                            .iter()
                            .map(|a| (a.question_id.clone(), a.text.clone()))
                            .collect(),
                    ),
                    AnswerDecision::RouteToUser { note } => {
                        FederatedDecision::RouteToUser(note.clone())
                    }
                };
                runtime
                    .federation_answer_group(FederatedAnswer {
                        context: OpContext {
                            request_hash: hash(&(
                                "answer_group",
                                &answer.remote_lane_id,
                                &answer.group_id,
                                answer.management_revision,
                                answer.routing_revision,
                                &answer.decision,
                            )),
                            peer_id: answer.peer_id,
                            expected_instance: answer.expected_instance,
                            op_id: answer.op_id,
                            at_ns,
                        },
                        remote_lane_id: answer.remote_lane_id,
                        group_id: answer.group_id,
                        management_revision: answer.management_revision,
                        routing_revision: answer.routing_revision,
                        decision,
                    })
                    .map(op_reply)
                    .map_err(from_lane)
            }
        }
    }

    pub(in crate::ingress) fn federation_query(
        &self,
        query: &FederationQuery,
    ) -> Result<QueryReply, WorkbenchError> {
        self.require_federation()?;
        let runtime = self.service().runtime();
        let reply = match query {
            FederationQuery::FetchJournal(fetch) => {
                let page = runtime
                    .federation_fetch_journal(
                        &fetch.peer_id,
                        &fetch.expected_instance,
                        fetch.after_seq,
                        fetch.max_rows,
                        fetch.max_bytes,
                    )
                    .map_err(from_lane)?;
                FederationReply::Journal(JournalPage {
                    head_seq: page.head_seq,
                    anchor: page.anchor.map(anchor),
                    rows: page
                        .rows
                        .into_iter()
                        .map(|r| JournalRow {
                            seq: r.seq,
                            notice_id: r.notice_id,
                            remote_lane_id: r.remote_lane_id,
                            local_lane_id: r.local_lane_id,
                            kind: r.kind,
                            terminal: r.terminal,
                            body_json: r.body_json,
                            body_sha256: r.body_sha256,
                        })
                        .collect(),
                })
            }
            FederationQuery::GetRemoteLaneStates(states) => {
                let page = runtime
                    .federation_lane_states(
                        &states.peer_id,
                        &states.expected_instance,
                        states.remote_lane_ids.clone(),
                        states.max_bytes,
                    )
                    .map_err(from_lane)?;
                FederationReply::LaneStates(LaneStatesPage {
                    head_seq: page.head_seq,
                    lanes: page
                        .lanes
                        .into_iter()
                        .map(|l| LaneStateView {
                            remote_lane_id: l.remote_lane_id,
                            ended: l.ended,
                            terminal_seq: l.terminal_seq,
                            state_json: l.state_json,
                        })
                        .collect(),
                    unknown: page.unknown,
                    deferred: page.deferred,
                })
            }
            FederationQuery::ListLeadQuestions(questions) => {
                let cursor = match questions.cursor.as_deref() {
                    Some(text) => {
                        Some(serde_json::from_str(text).map_err(|_| failure("stale_cursor"))?)
                    }
                    None => None,
                };
                let page = runtime
                    .federation_lead_questions(
                        &questions.peer_id,
                        &questions.expected_instance,
                        cursor,
                    )
                    .map_err(from_lane)?;
                let next_cursor = page
                    .next_cursor
                    .as_ref()
                    .map(|c| serde_json::to_string(c).unwrap_or_default());
                FederationReply::LeadQuestions(LeadQuestionsPage {
                    page_json: serde_json::json!({
                        "questions": page.questions,
                        "unreadable_pending": page.unreadable_pending,
                        "has_more": page.has_more,
                    })
                    .to_string(),
                    next_cursor,
                })
            }
        };
        Ok(QueryReply::Federation(reply))
    }

    /// Opening a lane is new work a preparing host refuses; the rest acts on lanes that already
    /// exist.
    pub(in crate::ingress) fn federation_command_access(
        command: &FederationCommand,
    ) -> crate::bootstrap::restart::CommandAccess {
        use crate::bootstrap::restart::CommandAccess;
        match command {
            FederationCommand::OpenRemoteLane(_) => CommandAccess::NewWork,
            _ => CommandAccess::ExistingInput,
        }
    }
}
