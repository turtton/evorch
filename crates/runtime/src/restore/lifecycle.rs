//! A result body is not a receipt. Runtime can prove only an undispatched
//! call here; the same snapshot must contain the complete batch.
use super::{InterruptedToolCall, cancelled_tool_calls};
use crate::quiesce::LifecycleInterrupt;
use providers::{ContentBlock, Message, Role, ToolResultContent};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: serde_json::json!({}),
        }
    }

    fn result(id: &str, text: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_call_id: id.into(),
            is_error: true,
            content: vec![ToolResultContent::Text { text: text.into() }],
        }
    }

    #[test]
    fn recovery_receipt_requires_proven_non_dispatch_and_a_complete_batch() {
        let reason = LifecycleInterrupt::Restart;
        let receipt = LifecycleReceipt {
            call_id: "shell".into(),
            reason,
        };
        let wave = vec![
            Message {
                role: Role::Assistant,
                content: vec![call("shell", "shell"), call("sibling", "write")],
            },
            Message {
                role: Role::User,
                content: vec![
                    result("shell", reason.result(false)),
                    result("sibling", "failed normally"),
                ],
            },
        ];
        assert!(uncertain_calls(&wave, std::slice::from_ref(&receipt)).is_empty());
        assert!(ensure_verified_on_recovery(&wave, std::slice::from_ref(&receipt), "run").is_ok());
        // Identical bytes from an unjoined task, a crash or a forged tool aren't evidence.
        let mut unsafe_dispatch = wave.clone();
        unsafe_dispatch[1].content[0] = result("shell", reason.result(true));
        assert_eq!(
            uncertain_calls(&unsafe_dispatch, std::slice::from_ref(&receipt))[0].call_id,
            "shell"
        );
        assert!(
            ensure_verified_on_recovery(&unsafe_dispatch, std::slice::from_ref(&receipt), "run")
                .is_err()
        );
        assert_eq!(uncertain_calls(&wave, &[])[0].call_id, "shell");
        assert!(ensure_verified_on_recovery(&wave, &[], "run").is_err());
        for duplicate in [false, true] {
            let mut malformed = wave.clone();
            let sibling = malformed[1].content.pop().unwrap();
            if duplicate {
                malformed[1].content.extend([sibling.clone(), sibling]);
            }
            assert_eq!(
                uncertain_calls(&malformed, std::slice::from_ref(&receipt)).len(),
                1
            );
            assert!(
                ensure_verified_on_recovery(&malformed, std::slice::from_ref(&receipt), "run")
                    .is_err()
            );
        }
        for general in ["cancelled", "stopped", "wait cancelled"] {
            let mut ordinary = wave.clone();
            ordinary[1].content[0] = result("shell", general);
            assert_eq!(
                uncertain_calls(&ordinary, std::slice::from_ref(&receipt))[0].call_id,
                "shell"
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleReceipt {
    pub(crate) call_id: String,
    pub(crate) reason: LifecycleInterrupt,
}

impl super::RestoredState {
    /// Positional provenance may be replaced independently of execution
    /// evidence. Keep only receipts still backed by an entire copied batch.
    pub(crate) fn take_lifecycle_receipts(&mut self) -> Vec<LifecycleReceipt> {
        std::mem::take(&mut self.provenance.lifecycle_receipts)
    }

    pub(crate) fn retain_lifecycle_receipts(&mut self, receipts: Vec<LifecycleReceipt>) {
        self.provenance.lifecycle_receipts = recoverable_receipts(&self.messages, &receipts);
    }
}

fn blocks(messages: &[Message]) -> impl Iterator<Item = &ContentBlock> {
    messages.iter().flat_map(|m| &m.content)
}

fn matches_receipt(block: &ContentBlock, receipt: &LifecycleReceipt) -> bool {
    matches!(block, ContentBlock::ToolResult { tool_call_id, content, is_error: true }
        if tool_call_id == &receipt.call_id
            && matches!(content.first(), Some(ToolResultContent::Text { text })
                if text.lines().next() == Some(receipt.reason.result(false))))
}

fn verified<'a>(messages: &[Message], receipts: &'a [LifecycleReceipt]) -> BTreeSet<&'a str> {
    if receipts.is_empty() {
        return BTreeSet::new();
    }
    let mut uses = BTreeMap::<&str, usize>::new();
    let mut results = BTreeMap::<&str, usize>::new();
    for block in blocks(messages) {
        match block {
            ContentBlock::ToolUse { id, .. } => *uses.entry(id).or_default() += 1,
            ContentBlock::ToolResult { tool_call_id, .. } => {
                *results.entry(tool_call_id).or_default() += 1
            }
            _ => {}
        }
    }
    let mut candidates = BTreeMap::new();
    for receipt in receipts {
        candidates
            .entry(receipt.call_id.as_str())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(receipt));
    }
    let mut verified = BTreeSet::new();
    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::Assistant)
    {
        let batch: BTreeMap<_, _> = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, .. } => Some((id.as_str(), name.as_str())),
                _ => None,
            })
            .collect();
        if batch.is_empty() || !batch.keys().any(|id| candidates.contains_key(id)) {
            continue;
        }
        let answers: BTreeMap<_, _> = blocks_until_next_turn(&messages[index + 1..])
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_call_id, .. } => {
                    Some((tool_call_id.as_str(), block))
                }
                _ => None,
            })
            .collect();
        if !batch.keys().all(|id| {
            uses.get(id) == Some(&1) && results.get(id) == Some(&1) && answers.contains_key(id)
        }) {
            continue;
        }
        for id in batch.keys().copied() {
            let Some(Some(receipt)) = candidates.get(id) else {
                continue;
            };
            if matches_receipt(answers[id], receipt) {
                verified.insert(receipt.call_id.as_str());
            }
        }
    }
    verified
}

fn blocks_until_next_turn(messages: &[Message]) -> impl Iterator<Item = &ContentBlock> {
    messages
        .iter()
        .take_while(|m| m.role != Role::Assistant)
        .flat_map(|m| &m.content)
}

/// The receipt may be kept across a subsequent, legitimate compaction. At
/// issuance the batch is still in the visible window, before the next request.
pub(super) fn recoverable_receipts(
    messages: &[Message],
    receipts: &[LifecycleReceipt],
) -> Vec<LifecycleReceipt> {
    let verified = verified(messages, receipts);
    receipts
        .iter()
        .filter(|r| verified.contains(r.call_id.as_str()))
        .cloned()
        .collect()
}

pub(super) fn ensure_latest_batch_visible(
    context: &crate::AgentContext,
    end: usize,
) -> Result<(), super::SnapshotError> {
    let receipts = &context.provenance.lifecycle_receipts;
    if receipts.is_empty() {
        return Ok(());
    }
    let Some(latest) = context.messages[..end]
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
    else {
        return Ok(());
    };
    let ids: BTreeSet<_> = latest
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    if receipts
        .iter()
        .any(|receipt| ids.contains(receipt.call_id.as_str()))
    {
        let visible = context.visible_messages();
        let checked = verified(&visible, receipts);
        if receipts.iter().any(|receipt| {
            ids.contains(receipt.call_id.as_str()) && !checked.contains(receipt.call_id.as_str())
        }) {
            return Err(super::SnapshotError::ResumeIntent(
                "lifecycle interruption is not visible in a complete tool batch".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn ensure_verified_on_recovery(
    messages: &[Message],
    receipts: &[LifecycleReceipt],
    run_id: &str,
) -> Result<(), crate::RuntimeError> {
    let validated = verified(messages, receipts);
    let unconfirmed = blocks(messages).any(|block| matches!(block,
        ContentBlock::ToolResult { tool_call_id, content, is_error: true }
            if !validated.contains(tool_call_id.as_str()) && content.iter().any(|part| matches!(part,
                ToolResultContent::Text { text } if text.lines().next().is_some_and(LifecycleInterrupt::matches_result)))));
    if unconfirmed || validated.len() != receipts.len() {
        return Err(crate::RuntimeError::RunRestoreFailed {
            run_id: run_id.into(),
            reason: crate::RunRestoreFailure::UnsupportedConfig(
                super::recovery::UNRESOLVED_TOOL_CALLS_REASON.into(),
            ),
        });
    }
    Ok(())
}

pub(super) fn uncertain_calls(
    messages: &[Message],
    receipts: &[LifecycleReceipt],
) -> Vec<InterruptedToolCall> {
    let verified = verified(messages, receipts);
    cancelled_tool_calls(messages)
        .into_iter()
        .filter(|call| !verified.contains(call.call_id.as_str()))
        .collect()
}
