//! A result body is not a receipt. Even joined-task evidence needs the
//! complete wave and the exact normalized result in the same snapshot.
use super::{InterruptedToolCall, cancelled_tool_calls};
use crate::quiesce::LifecycleInterrupt;
use providers::{ContentBlock, Message, Role, ToolResultContent};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use storage::recovery::restart::restart_digest;
use tools::result::{BEFORE_EFFECT, BEFORE_RETRY};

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
            after_dispatch: None,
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
        assert!(uncertain_calls(&wave, std::slice::from_ref(&receipt), &[], None).is_empty());
        assert!(
            ensure_verified_on_recovery(&wave, std::slice::from_ref(&receipt), &[], "run").is_ok()
        );
        // Identical bytes from an unjoined task, a crash or a forged tool aren't evidence.
        let mut unsafe_dispatch = wave.clone();
        unsafe_dispatch[1].content[0] = result("shell", reason.result(true));
        assert_eq!(
            uncertain_calls(&unsafe_dispatch, std::slice::from_ref(&receipt), &[], None)[0].call_id,
            "shell"
        );
        assert!(
            ensure_verified_on_recovery(
                &unsafe_dispatch,
                std::slice::from_ref(&receipt),
                &[],
                "run"
            )
            .is_err()
        );
        assert_eq!(uncertain_calls(&wave, &[], &[], None)[0].call_id, "shell");
        assert!(ensure_verified_on_recovery(&wave, &[], &[], "run").is_err());
        for duplicate in [false, true] {
            let mut malformed = wave.clone();
            let sibling = malformed[1].content.pop().unwrap();
            if duplicate {
                malformed[1].content.extend([sibling.clone(), sibling]);
            }
            assert_eq!(
                uncertain_calls(&malformed, std::slice::from_ref(&receipt), &[], None).len(),
                1
            );
            assert!(
                ensure_verified_on_recovery(&malformed, std::slice::from_ref(&receipt), &[], "run")
                    .is_err()
            );
        }
        for general in ["cancelled", "stopped", "wait cancelled"] {
            let mut ordinary = wave.clone();
            ordinary[1].content[0] = result("shell", general);
            assert_eq!(
                uncertain_calls(&ordinary, std::slice::from_ref(&receipt), &[], None)[0].call_id,
                "shell"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_cloud_text_is_uncertain_only_for_an_environment_call_of_the_ledger() {
        let ledger = std::collections::HashSet::from(["a".to_owned(), "b".to_owned()]);
        let messages = [
            Message {
                role: Role::Assistant,
                content: vec![
                    call("a", "shell"),
                    call("b", "skill_load"),
                    call("c", "shell"),
                ],
            },
            Message {
                role: Role::User,
                content: ["a", "b", "c"]
                    .map(|id| result(id, crate::cloud_exec::ENVIRONMENT_INTERRUPTED))
                    .to_vec(),
            },
        ];
        let uncertain = |cloud| {
            uncertain_calls(&messages, &[], &[], cloud)
                .into_iter()
                .map(|call| call.call_id)
                .collect::<Vec<_>>()
        };

        assert_eq!(uncertain(Some(&ledger)), ["a"]);
        assert_eq!(uncertain(None), Vec::<String>::new());
    }

    #[test]
    fn ordinary_multiline_error_is_not_a_pre_dispatch_shutdown_receipt() {
        let text = format!(
            "Log excerpt follows:\n{}",
            LifecycleInterrupt::Shutdown.result(false)
        );
        let messages = [Message {
            role: Role::User,
            content: vec![result("shell", &text)],
        }];
        assert!(ensure_verified_on_recovery(&messages, &[], &[], "run").is_ok());
    }

    #[test]
    fn joined_shutdown_evidence_binds_operation_result_owner_and_complete_wave() {
        let run_id = crate::RunId::new(1);
        let call = call("eval", "eval_apply_config");
        let result = result("eval", BEFORE_EFFECT);
        let mut evidence = JoinedShutdownCall {
            run_id,
            incarnation: "old".into(),
            execution_attempt: 1,
            wave: 2,
            joined_task: "dispatch/2/eval".into(),
            outcome: JoinedShutdownOutcome::InterruptedBeforeEffect {
                operation: ShutdownOperation::EvalApplyConfig,
            },
            result_digest: String::new(),
        };
        evidence.result_digest = evidence.digest(&call, &result).unwrap();
        let receipt = LifecycleReceipt {
            call_id: "eval".into(),
            reason: LifecycleInterrupt::Shutdown,
            after_dispatch: Some(Box::new(evidence.clone())),
        };
        let wave = vec![
            Message {
                role: Role::Assistant,
                content: vec![call, self::call("other", "read")],
            },
            Message {
                role: Role::User,
                content: vec![result, self::result("other", "real result")],
            },
        ];
        let observation = ShutdownDispatchJoin {
            call_id: "eval".into(),
            run_id,
            incarnation: "old".into(),
            execution_attempt: 1,
            wave: 2,
            task_id: "dispatch/2/eval".into(),
            outcome: JoinedShutdownOutcome::InterruptedBeforeEffect {
                operation: ShutdownOperation::EvalApplyConfig,
            },
            call_digest: restart_digest(&wave[0].content[0]).unwrap(),
            normalized_result_digest: restart_digest(&wave[1].content[0]).unwrap(),
        };
        let joins = std::slice::from_ref(&observation);
        let id = run_id.to_string();
        let verify = |messages: &[Message], receipt: &LifecycleReceipt| {
            ensure_verified_on_recovery(messages, std::slice::from_ref(receipt), joins, &id)
        };
        assert!(verify(&wave, &receipt).is_ok());
        assert!(
            ensure_verified_on_recovery(&wave, std::slice::from_ref(&receipt), &[], &id).is_err()
        );
        assert!(
            ensure_verified_on_recovery(
                &wave,
                std::slice::from_ref(&receipt),
                &[observation.clone(), observation.clone()],
                &id
            )
            .is_err()
        );
        assert!(ensure_verified_on_recovery(&wave, &[], joins, &id).is_err());
        assert!(
            ensure_verified_on_recovery(&wave, std::slice::from_ref(&receipt), joins, "other-run")
                .is_err()
        );
        let mut incomplete = wave.clone();
        incomplete[1].content.pop();
        assert!(verify(&incomplete, &receipt).is_err());
        let mut modified = wave.clone();
        modified[1].content[0] = self::result("eval", &format!("{BEFORE_EFFECT}\nchanged"));
        assert!(verify(&modified, &receipt).is_err());
        let mut rewritten = evidence.clone();
        rewritten.result_digest = rewritten
            .digest(&modified[0].content[0], &modified[1].content[0])
            .unwrap();
        assert!(
            verify(
                &modified,
                &LifecycleReceipt {
                    after_dispatch: Some(Box::new(rewritten)),
                    ..receipt.clone()
                }
            )
            .is_err()
        );
        let mut changed_args = wave.clone();
        let ContentBlock::ToolUse { input, .. } = &mut changed_args[0].content[0] else {
            unreachable!()
        };
        *input = serde_json::json!({"plan_id": "different"});
        let mut rewritten = evidence.clone();
        rewritten.result_digest = rewritten
            .digest(&changed_args[0].content[0], &changed_args[1].content[0])
            .unwrap();
        assert!(
            verify(
                &changed_args,
                &LifecycleReceipt {
                    after_dispatch: Some(Box::new(rewritten)),
                    ..receipt.clone()
                },
            )
            .is_err(),
            "a recomputed receipt cannot change the dispatch's recorded ToolUse"
        );
        for wrong in [
            JoinedShutdownCall {
                execution_attempt: 2,
                ..evidence.clone()
            },
            JoinedShutdownCall {
                wave: 3,
                ..evidence.clone()
            },
            JoinedShutdownCall {
                incarnation: "different-owner".into(),
                ..evidence.clone()
            },
            JoinedShutdownCall {
                joined_task: "different-task".into(),
                ..evidence.clone()
            },
            JoinedShutdownCall {
                joined_task: "  ".into(),
                ..evidence.clone()
            },
            JoinedShutdownCall {
                outcome: JoinedShutdownOutcome::InterruptedBeforeEffect {
                    operation: ShutdownOperation::EvalStart,
                },
                ..evidence.clone()
            },
        ] {
            let mut wrong = wrong;
            wrong.result_digest = wrong
                .digest(&wave[0].content[0], &wave[1].content[0])
                .unwrap();
            assert!(
                verify(
                    &wave,
                    &LifecycleReceipt {
                        after_dispatch: Some(Box::new(wrong)),
                        ..receipt.clone()
                    }
                )
                .is_err()
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleReceipt {
    pub(crate) call_id: String,
    pub(crate) reason: LifecycleInterrupt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) after_dispatch: Option<Box<JoinedShutdownCall>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownOperation {
    ShellStart,
    ShellStdinOrClose,
    FileOperation,
    ExecutorBody,
    EvalStart,
    EvalApplyConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum JoinedShutdownOutcome {
    InterruptedBeforeEffect { operation: ShutdownOperation },
    FirstAttemptCompletedRetryInterrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinedShutdownCall {
    run_id: crate::RunId,
    incarnation: String,
    execution_attempt: u64,
    wave: u64,
    /// Joined owner of the original dispatch, not an approval entry or token.
    joined_task: String,
    outcome: JoinedShutdownOutcome,
    result_digest: String,
}

/// A completed join of the task issued by the dispatch owner. This is recorded
/// separately from the approval outcome and is not reconstructed from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownDispatchJoin {
    call_id: String,
    run_id: crate::RunId,
    incarnation: String,
    execution_attempt: u64,
    wave: u64,
    task_id: String,
    outcome: JoinedShutdownOutcome,
    /// Original ToolUse block from the message wave, before executor rewriting.
    call_digest: String,
    normalized_result_digest: String,
}

impl JoinedShutdownCall {
    fn digest(&self, call: &ContentBlock, result: &ContentBlock) -> Option<String> {
        restart_digest(&(
            "joined-shutdown-call-v5",
            self.run_id,
            &self.incarnation,
            self.execution_attempt,
            self.wave,
            &self.joined_task,
            self.outcome,
            call,
            result,
        ))
        .ok()
    }
}

impl ShutdownDispatchJoin {
    pub(crate) fn observed(
        run_id: crate::RunId,
        incarnation: String,
        execution_attempt: u64,
        wave: u64,
        (task_id, call_digest): (tokio::task::Id, String),
        outcome: JoinedShutdownOutcome,
        (call, result): (&ContentBlock, &ContentBlock),
    ) -> Option<(Self, LifecycleReceipt)> {
        let ContentBlock::ToolUse { id, .. } = call else {
            return None;
        };
        let join = Self {
            call_id: id.clone(),
            run_id,
            incarnation,
            execution_attempt,
            wave,
            task_id: task_id.to_string(),
            outcome,
            call_digest,
            normalized_result_digest: restart_digest(result).ok()?,
        };
        let evidence = join.expected(call, result)?;
        let receipt = LifecycleReceipt {
            call_id: id.clone(),
            reason: LifecycleInterrupt::Shutdown,
            after_dispatch: Some(Box::new(evidence)),
        };
        Some((join, receipt))
    }

    fn expected(&self, call: &ContentBlock, result: &ContentBlock) -> Option<JoinedShutdownCall> {
        let ContentBlock::ToolUse { id, name, input } = call else {
            return None;
        };
        let ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error: true,
        } = result
        else {
            return None;
        };
        if id != &self.call_id
            || tool_call_id != id
            || self.incarnation.trim().is_empty()
            || self.execution_attempt == 0
            || self.wave == 0
            || self.task_id.trim().is_empty()
            || restart_digest(call).ok()? != self.call_digest
            || restart_digest(result).ok()? != self.normalized_result_digest
        {
            return None;
        }
        let (operation_ok, marker) = match self.outcome {
            JoinedShutdownOutcome::InterruptedBeforeEffect { operation } => {
                let action = input.get("action");
                let matches = match operation {
                    ShutdownOperation::ShellStart => {
                        name == "shell"
                            // Shell drops null optional arguments before execution.
                            && (action.is_none_or(serde_json::Value::is_null)
                                || action.and_then(serde_json::Value::as_str) == Some("start"))
                    }
                    ShutdownOperation::ShellStdinOrClose => {
                        name == "shell"
                            && action.and_then(serde_json::Value::as_str) == Some("stdin")
                    }
                    ShutdownOperation::FileOperation => matches!(
                        name.as_str(),
                        "read" | "write" | "edit" | "grep" | "code_symbols" | "apply_patch"
                    ),
                    ShutdownOperation::ExecutorBody => true,
                    ShutdownOperation::EvalStart => name == "eval_start",
                    ShutdownOperation::EvalApplyConfig => name == "eval_apply_config",
                };
                (matches, BEFORE_EFFECT)
            }
            JoinedShutdownOutcome::FirstAttemptCompletedRetryInterrupted => (true, BEFORE_RETRY),
        };
        if !operation_ok || !contains_marker(content, |line| line == marker) {
            return None;
        }
        let mut expected = JoinedShutdownCall {
            run_id: self.run_id,
            incarnation: self.incarnation.clone(),
            execution_attempt: self.execution_attempt,
            wave: self.wave,
            joined_task: self.task_id.clone(),
            outcome: self.outcome,
            result_digest: String::new(),
        };
        expected.result_digest = expected.digest(call, result)?;
        Some(expected)
    }
}

fn contains_marker(parts: &[ToolResultContent], matches: impl Fn(&str) -> bool) -> bool {
    parts.iter().any(|part| match part {
        ToolResultContent::Text { text } => text.lines().any(&matches),
        _ => false,
    })
}

impl super::RestoredState {
    /// Positional provenance may be replaced independently of execution
    /// evidence. Keep only receipts still backed by an entire copied batch.
    pub(crate) fn take_lifecycle_receipts(
        &mut self,
    ) -> (Vec<LifecycleReceipt>, Vec<ShutdownDispatchJoin>) {
        (
            std::mem::take(&mut self.provenance.lifecycle_receipts),
            std::mem::take(&mut self.provenance.shutdown_dispatch_joins),
        )
    }

    pub(crate) fn retain_lifecycle_receipts(
        &mut self,
        (receipts, joins): (Vec<LifecycleReceipt>, Vec<ShutdownDispatchJoin>),
    ) {
        (
            self.provenance.lifecycle_receipts,
            self.provenance.shutdown_dispatch_joins,
        ) = recoverable_receipts(&self.messages, &receipts, &joins);
    }
}

fn blocks(messages: &[Message]) -> impl Iterator<Item = &ContentBlock> {
    messages.iter().flat_map(|m| &m.content)
}

fn matches_receipt(
    call: &ContentBlock,
    result: &ContentBlock,
    receipt: &LifecycleReceipt,
    joins: &[ShutdownDispatchJoin],
) -> bool {
    let ContentBlock::ToolResult {
        tool_call_id,
        content,
        is_error: true,
    } = result
    else {
        return false;
    };
    tool_call_id == &receipt.call_id
        && match &receipt.after_dispatch {
            Some(evidence) => {
                let mut observations = joins.iter().filter(|j| j.call_id == receipt.call_id);
                let (Some(join), None) = (observations.next(), observations.next()) else {
                    return false;
                };
                receipt.reason == LifecycleInterrupt::Shutdown
                    && join.expected(call, result).as_ref() == Some(evidence.as_ref())
            }
            None => {
                !joins.iter().any(|join| join.call_id == receipt.call_id)
                    && matches!(content.first(), Some(ToolResultContent::Text { text })
                    if text.lines().next() == Some(receipt.reason.result(false)))
            }
        }
}

fn verified<'a>(
    messages: &[Message],
    receipts: &'a [LifecycleReceipt],
    joins: &[ShutdownDispatchJoin],
) -> BTreeSet<&'a str> {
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
                ContentBlock::ToolUse { id, .. } => Some((id.as_str(), block)),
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
            if matches_receipt(batch[id], answers[id], receipt, joins) {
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
    joins: &[ShutdownDispatchJoin],
) -> (Vec<LifecycleReceipt>, Vec<ShutdownDispatchJoin>) {
    let verified = verified(messages, receipts, joins);
    (
        receipts
            .iter()
            .filter(|r| verified.contains(r.call_id.as_str()))
            .cloned()
            .collect(),
        joins
            .iter()
            .filter(|j| verified.contains(j.call_id.as_str()))
            .cloned()
            .collect(),
    )
}

pub(super) fn ensure_latest_batch_visible(
    context: &crate::AgentContext,
    end: usize,
) -> Result<(), super::SnapshotError> {
    if context.unproven_shutdown {
        return Err(super::SnapshotError::ResumeIntent(
            "shutdown approval result lacks matching execution evidence".into(),
        ));
    }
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
        let checked = verified(
            &visible,
            receipts,
            &context.provenance.shutdown_dispatch_joins,
        );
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
    joins: &[ShutdownDispatchJoin],
    run_id: &str,
) -> Result<(), crate::RuntimeError> {
    let validated = verified(messages, receipts, joins);
    let unconfirmed = blocks(messages).any(|block| {
        let ContentBlock::ToolResult { tool_call_id, content, is_error: true } = block else {
            return false;
        };
        let pre_dispatch = matches!(
            content.first(),
            Some(ToolResultContent::Text { text }) if text.lines().next().is_some_and(LifecycleInterrupt::matches_result)
        );
        !validated.contains(tool_call_id.as_str())
            && (pre_dispatch || contains_marker(content, |line| matches!(line, BEFORE_EFFECT | BEFORE_RETRY)))
    });
    let wrong_run = receipts.iter().any(|receipt| {
        receipt
            .after_dispatch
            .as_ref()
            .is_some_and(|e| e.run_id.to_string() != run_id)
    });
    let unmatched_join = joins
        .iter()
        .any(|join| !validated.contains(join.call_id.as_str()));
    if unconfirmed || wrong_run || unmatched_join || validated.len() != receipts.len() {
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
    joins: &[ShutdownDispatchJoin],
    cloud: Option<&std::collections::HashSet<String>>,
) -> Vec<InterruptedToolCall> {
    let verified = verified(messages, receipts, joins);
    cancelled_tool_calls(messages, cloud)
        .into_iter()
        .filter(|call| !verified.contains(call.call_id.as_str()))
        .collect()
}
