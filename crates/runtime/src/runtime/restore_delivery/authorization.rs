use super::*;

impl AgentRuntime {
    /// Whether `token` is still the current, uninterrupted execution of the live run `parent`.
    /// Judged under the caller's intents, admissions and runs locks, so that it is ordered
    /// against a replacement of the execution and against a cancellation of the subtree.
    pub(super) fn parent_execution_current(
        parent: RunId,
        token: &cancellation::PublicationToken,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        admissions: &HashMap<RunId, admission::Admission>,
        runs: &HashMap<RunId, RunEntry>,
    ) -> bool {
        cancellation::current_execution(parent, intents, admissions, runs).is_some_and(
            |execution| {
                execution.publication().same_execution(token)
                    && !execution.cancelled()
                    && !execution.cancel_tx.borrow().is_interrupted()
            },
        ) && runs.get(&parent).is_some_and(is_live)
    }

    pub(super) fn authorize_restore(
        &self,
        runs: &HashMap<RunId, RunEntry>,
        sender: RunId,
        recipient: (RunId, Option<RunId>),
        message: &AgentMessage,
    ) -> Result<(), RuntimeError> {
        let sender_entry = runs.get(&sender).ok_or_else(|| unknown_run(sender))?;
        let (recipient, parent) = recipient;
        let denied = |detail: &str| RuntimeError::MessageDenied {
            sender,
            recipient,
            detail: detail.into(),
        };
        if sender == recipient {
            return Err(denied("自己宛てのメッセージは許可されていません"));
        }
        if message.kind == AgentMessageKind::Steering && parent != Some(sender) {
            return Err(denied("steering は親から子へのみ許可されています"));
        }
        if sender_entry.parent != Some(recipient) && parent != Some(sender) {
            return Err(denied(
                "親子関係のない run 間のメッセージは許可されていません",
            ));
        }
        if message.kind == AgentMessageKind::Reply {
            let id = message
                .reply_to
                .as_ref()
                .ok_or_else(|| denied("Reply には reply_to が必要です"))?;
            let sent = self
                .shared
                .sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !sent
                .get(id)
                .is_some_and(|record| record.recipient == sender && record.sender == recipient)
            {
                return Err(RuntimeError::UnknownMessage {
                    message_id: id.clone(),
                });
            }
        }
        Ok(())
    }
}
