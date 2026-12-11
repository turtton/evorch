//! The clean stop an update sends, and what it is judged to have done.
//!
//! The judgement reads the core's own evidence first: the facts of this operation (same
//! epoch, same operation id) that the connection recorded. An accepted Seal in the watch wins
//! over whatever the reply says, because a connection that closes before the reply arrives
//! settles the reply as "outcome unknown" even when the Seal was already recorded. Only
//! without such evidence does the reply decide, and a reply that is still outstanding is
//! "not decided yet": the connection settles every waiter when it closes.
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use tokio::sync::watch;
use workbench_client::{ClientError, ConnectionState, StopUpdate, TransportError, WorkbenchClient};
use workbench_protocol::{
    commands::CommandReply,
    namespaces::lifecycle::{
        AdminId,
        restart::{RequestCleanStop, StopFact, StopTerminal},
    },
    wire::InstanceEpoch,
};

type Reply = Pin<Box<dyn Future<Output = Result<CommandReply, ClientError>> + Send>>;

/// What the stop did, as far as it can be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::core_client) enum Verdict {
    /// Nothing is decided yet: keep following.
    Pending,
    /// The request definitely never ran.
    Unsent(String),
    /// The core refused it (or is already stopping for another request).
    Rejected(String),
    /// The core accepted it and sealed.
    Sealed,
    /// It may have run, but no Seal was confirmed.
    Unresolved(String),
}

/// The verdict of the evidence so far. `closed` is whether the transport has ended; `reply` is
/// `None` while the command's reply is outstanding.
pub(in crate::core_client) fn judge(
    update: &StopUpdate,
    reply: Option<&Result<CommandReply, ClientError>>,
    closed: bool,
) -> Verdict {
    match &update.decision {
        Some(StopFact::OwnerRejected { reason }) => {
            return Verdict::Rejected(format!("the core refused the stop ({reason:?})"));
        }
        Some(StopFact::AlreadyStopping { .. }) => {
            return Verdict::Rejected("the core is already stopping".into());
        }
        Some(StopFact::OwnerAccepted { .. }) => {
            return match &update.terminal {
                Some(StopTerminal::Sealed { .. }) => Verdict::Sealed,
                Some(StopTerminal::Unsealed { reason } | StopTerminal::Unconfirmed { reason }) => {
                    Verdict::Unresolved(format!("the seal was not confirmed ({reason:?})"))
                }
                // Accepted and not finished: the end of the transport is the end of the
                // evidence, once the reply is settled too.
                None if closed && reply.is_some() => {
                    Verdict::Unresolved("the connection ended before the seal was reported".into())
                }
                None => Verdict::Pending,
            };
        }
        Some(StopFact::Terminal { .. }) | None => {}
    }
    match reply {
        Some(Err(ClientError::Server(error))) => Verdict::Rejected(error.to_string()),
        Some(Err(ClientError::Transport(TransportError::OutcomeUnknown { .. }))) => {
            Verdict::Unresolved("the connection ended while the stop was outstanding".into())
        }
        Some(Err(error)) => Verdict::Unsent(error.to_string()),
        Some(Ok(_)) if closed => {
            Verdict::Unresolved("the connection ended before the core reported a decision".into())
        }
        Some(Ok(_)) | None => Verdict::Pending,
    }
}

/// The stop of one update: its watch, its reply and the connection they came from.
pub(in crate::core_client) struct Stop {
    watch: watch::Receiver<StopUpdate>,
    /// Outstanding until it is polled to the end.
    reply: Option<Reply>,
    outcome: Option<Result<CommandReply, ClientError>>,
    client: WorkbenchClient,
}

impl Stop {
    /// Register the watch, then queue the command. The request goes out at the first poll, and
    /// that poll is made here, so that a request that was never written is known as such.
    pub fn send(
        client: &WorkbenchClient,
        epoch: InstanceEpoch,
        operation_id: AdminId,
    ) -> Result<Self, ClientError> {
        let request = RequestCleanStop {
            expected_core_epoch: epoch,
            operation_id,
            confirmed: true,
            observation: None,
        };
        let watch = client.observe_clean_stop(&request)?;
        let sender = client.clone();
        let mut reply: Reply = Box::pin(async move { sender.request_clean_stop(request).await });
        let outcome = match reply.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        };
        Ok(Self {
            watch,
            reply: outcome.is_none().then_some(reply),
            outcome,
            client: client.clone(),
        })
    }

    /// Another receiver of this stop's facts.
    pub fn watch(&self) -> watch::Receiver<StopUpdate> {
        self.watch.clone()
    }

    fn closed(&self) -> bool {
        matches!(self.client.connection_state(), ConnectionState::Closed(_))
    }

    pub fn verdict(&self) -> Verdict {
        judge(&self.watch.borrow(), self.outcome.as_ref(), self.closed())
    }

    /// Wait until a fact arrives, the reply settles or the connection ends.
    async fn changed(&mut self) {
        // A connection that ended after the verdict was read has nothing more to wait for: the
        // caller judges again, and a closed one with its reply settled is never pending.
        if self.reply.is_none() && self.closed() {
            return;
        }
        let mut state = self.client.watch_connection();
        let waiting_for_end = self.reply.is_none() && !self.closed();
        tokio::select! {
            result = self.watch.changed() => {
                if result.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            result = async {
                match &mut self.reply {
                    Some(reply) => reply.await,
                    None => std::future::pending().await,
                }
            } => {
                self.reply = None;
                self.outcome = Some(result);
            }
            () = async {
                let _ = state
                    .wait_for(|state| matches!(state, ConnectionState::Closed(_)))
                    .await
                    .map(|_| ());
            }, if waiting_for_end => {}
        }
    }

    /// Follow the stop until it is decided. `show` sees every fact, to keep the Stop tab right.
    pub async fn decided(&mut self, mut show: impl FnMut(&StopUpdate)) -> Verdict {
        loop {
            show(&self.watch.borrow_and_update().clone());
            match self.verdict() {
                Verdict::Pending => self.changed().await,
                verdict => return verdict,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{namespaces::lifecycle::restart::StopTerminalReason, wire::Revision};

    fn accepted() -> StopUpdate {
        StopUpdate {
            decision: Some(StopFact::OwnerAccepted { observation: None }),
            terminal: None,
        }
    }
    fn sealed() -> StopUpdate {
        StopUpdate {
            terminal: Some(StopTerminal::Sealed {
                seal_id: AdminId::new("seal").unwrap(),
                seal_revision: Revision(1),
            }),
            ..accepted()
        }
    }
    fn unknown() -> Result<CommandReply, ClientError> {
        Err(TransportError::OutcomeUnknown {
            request_id: workbench_protocol::ids::RequestId::new("r").unwrap(),
        }
        .into())
    }

    #[test]
    fn an_accepted_seal_wins_over_a_reply_that_the_closing_connection_made_unknown() {
        for closed in [false, true] {
            assert_eq!(judge(&sealed(), Some(&unknown()), closed), Verdict::Sealed);
            assert_eq!(judge(&sealed(), None, closed), Verdict::Sealed);
        }
        // The control: without a Seal the same reply is unresolved, never a Seal.
        assert!(matches!(
            judge(&accepted(), Some(&unknown()), true),
            Verdict::Unresolved(_)
        ));
        assert!(matches!(
            judge(&StopUpdate::default(), Some(&unknown()), true),
            Verdict::Unresolved(_)
        ));
    }

    #[test]
    fn nothing_is_decided_while_the_reply_is_outstanding() {
        assert_eq!(judge(&StopUpdate::default(), None, false), Verdict::Pending);
        assert_eq!(judge(&accepted(), None, false), Verdict::Pending);
        // Closed, but the reply is not settled yet: still not decided.
        assert_eq!(judge(&accepted(), None, true), Verdict::Pending);
        assert_eq!(judge(&StopUpdate::default(), None, true), Verdict::Pending);
    }

    #[test]
    fn refusals_unsent_requests_and_unknown_outcomes_are_told_apart() {
        let server = ClientError::Server(workbench_protocol::WorkbenchError::new(
            workbench_protocol::ErrorCode::Internal,
            "busy",
            workbench_protocol::RetryAdvice::Never,
        ));
        assert!(matches!(
            judge(&StopUpdate::default(), Some(&Err(server)), false),
            Verdict::Rejected(_)
        ));
        let rejected = StopUpdate {
            decision: Some(StopFact::OwnerRejected {
                reason: workbench_protocol::namespaces::lifecycle::restart::StopRejection::Busy,
            }),
            terminal: None,
        };
        assert!(matches!(
            judge(&rejected, None, false),
            Verdict::Rejected(_)
        ));
        let already = StopUpdate {
            decision: Some(StopFact::AlreadyStopping { observation: None }),
            terminal: None,
        };
        assert!(matches!(judge(&already, None, false), Verdict::Rejected(_)));
        let gone: Result<CommandReply, ClientError> = Err(TransportError::Disconnected.into());
        assert!(matches!(
            judge(&StopUpdate::default(), Some(&gone), true),
            Verdict::Unsent(_)
        ));
        let unsealed = StopUpdate {
            terminal: Some(StopTerminal::Unsealed {
                reason: StopTerminalReason::SealNotCommitted,
            }),
            ..accepted()
        };
        assert!(matches!(
            judge(&unsealed, None, false),
            Verdict::Unresolved(_)
        ));
    }
}
