use super::*;
use std::sync::Mutex;
use workbench_host::admin::{StopDelivery, StopTerminalReader};
use workbench_protocol::{
    errors::WorkbenchError,
    namespaces::lifecycle::restart::{RequestCleanStop, StopFact, StopNotice},
};

#[derive(Default)]
pub(super) struct Mailbox {
    entries: Mutex<Vec<Entry>>,
    pub(super) changed: tokio::sync::Notify,
}

struct Entry {
    intent: RequestCleanStop,
    fact: Option<StopFact>,
    sent: bool,
    receipt: Option<ReplyResult>,
    terminal: Option<StopTerminalReader>,
}

impl Entry {
    fn notice(&self, fact: StopFact) -> StopNotice {
        StopNotice {
            core_epoch: self.intent.expected_core_epoch,
            operation_id: self.intent.operation_id.clone(),
            fact,
        }
    }

    fn terminal(&self) -> Option<StopNotice> {
        Some(self.notice(StopFact::Terminal {
            outcome: self.terminal.as_ref()?.borrow().clone()?,
        }))
    }
}

pub(super) enum Registration {
    New(StopDelivery),
    Replay(ReplyResult),
}

impl Mailbox {
    pub(super) fn register(
        self: &Arc<Self>,
        intent: RequestCleanStop,
    ) -> Result<Registration, WorkbenchError> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.intent.operation_id == intent.operation_id)
        {
            if entry.intent != intent {
                return Err(error(
                    ErrorCode::Conflict,
                    "clean-stop operation ID already used",
                ));
            }
            return Ok(Registration::Replay(entry.receipt.clone().unwrap_or_else(
                || {
                    stop_receipt(workbench_protocol::namespaces::lifecycle::AdminReceipt {
                        operation_id: intent.operation_id,
                        state:
                            workbench_protocol::namespaces::lifecycle::AdminOperationState::Unknown,
                        outcome: workbench_protocol::namespaces::lifecycle::AdminOutcome::Unknown,
                        audit_warning: true,
                    })
                },
            )));
        }
        if entries.len() >= 32 {
            return Err(error(
                ErrorCode::Busy,
                "clean-stop correlation limit reached",
            ));
        }
        let observed = intent.observation.as_ref().is_none_or(|observation| {
            entries.iter().any(|entry| {
                entry.sent
                    && match &entry.fact {
                        Some(
                            StopFact::OwnerAccepted {
                                observation: Some(issued),
                            }
                            | StopFact::AlreadyStopping {
                                observation: Some(issued),
                            },
                        ) => issued == observation,
                        _ => false,
                    }
            })
        });
        if !observed {
            return Err(error(
                ErrorCode::Conflict,
                "clean-stop observation not issued on this connection",
            ));
        }
        let index = entries.len();
        entries.push(Entry {
            intent,
            fact: None,
            sent: false,
            receipt: None,
            terminal: None,
        });
        let mailbox = self.clone();
        Ok(Registration::New(Box::new(move |fact, terminal| {
            let mut entries = mailbox.entries.lock().unwrap();
            entries[index].fact = Some(fact);
            entries[index].terminal = terminal;
            mailbox.changed.notify_one();
        })))
    }

    pub(super) fn receipt(
        &self,
        operation: &workbench_protocol::namespaces::lifecycle::AdminId,
        reply: &ReplyResult,
    ) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .find(|entry| entry.intent.operation_id == *operation)
        {
            entry.receipt = Some(reply.clone());
        }
    }

    pub(super) fn pending(&self) -> Vec<(usize, StopNotice)> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                if e.sent {
                    None
                } else {
                    Some((i, e.notice(e.fact.clone()?)))
                }
            })
            .collect()
    }

    pub(super) fn sent(&self, index: usize) {
        self.entries.lock().unwrap()[index].sent = true;
    }

    pub(super) fn goodbye(&self) -> Vec<StopNotice> {
        let entries = self.entries.lock().unwrap();
        let facts = entries.iter().filter_map(|e| {
            if e.sent {
                None
            } else {
                Some(e.notice(e.fact.clone()?))
            }
        });
        facts
            .chain(entries.iter().filter_map(Entry::terminal))
            .collect()
    }
}

pub(super) fn intent(body: &RequestBody) -> Option<&RequestCleanStop> {
    use workbench_protocol::{
        commands::Command,
        namespaces::lifecycle::{
            LifecycleCommand,
            restart::{RestartCommand, RestartRequest},
        },
    };
    match body {
        RequestBody::Command(Command::Lifecycle(LifecycleCommand::Restart(
            RestartCommand::Request(RestartRequest::CleanStop(intent)),
        ))) => Some(intent),
        _ => None,
    }
}

pub(super) async fn submit(
    backend: &HostBackend,
    context: workbench_authority::IngressContext,
    body: RequestBody,
    delivery: StopDelivery,
) -> Result<ReplyResult, WorkbenchError> {
    use workbench_protocol::commands::Command;
    let RequestBody::Command(Command::Lifecycle(intent)) = body else {
        unreachable!()
    };
    let admin = backend.host.lock().unwrap().admin().ok_or_else(|| {
        error(
            ErrorCode::UnsupportedCapability,
            "management facade not registered",
        )
    })?;
    let authorized = admin.authorize_request(context, intent)?;
    let accepted = admin
        .submit_clean_stop(authorized, delivery)?
        .await
        .map_err(|_| error(ErrorCode::Internal, "clean-stop receipt unconfirmed"))??;
    Ok(stop_receipt(accepted.into_receipt()))
}

fn stop_receipt(receipt: workbench_protocol::namespaces::lifecycle::AdminReceipt) -> ReplyResult {
    use workbench_protocol::{
        commands::{CommandReply, CommandResult},
        namespaces::lifecycle::LifecycleResult,
    };
    ReplyResult::Success(ReplyPayload::Command(CommandReply::with_result(
        CommandResult::Lifecycle(LifecycleResult::Accepted(receipt)),
    )))
}
