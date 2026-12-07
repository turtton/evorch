use std::collections::{HashMap, HashSet};

use providers::{ContentBlock, Message, Role};

use super::estimator::estimate_tokens;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundaryMode {
    UserOnly,
    AllowToolRounds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CutBoundary {
    User,
    ToolRound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CutPlan {
    pub start: usize,
    pub end: usize,
    pub boundary: CutBoundary,
}

pub(crate) fn select_cut(
    messages: &[Message],
    keep_recent_tokens: u64,
    protected_prefix: usize,
    mode: BoundaryMode,
    min_end: usize,
) -> Option<CutPlan> {
    let prefix = protected_floor(messages, protected_prefix);
    let mut cut = messages.len();
    let mut kept_tokens = 0_u64;
    while cut > prefix && kept_tokens < keep_recent_tokens {
        cut -= 1;
        kept_tokens =
            kept_tokens.saturating_add(estimate_tokens(std::slice::from_ref(&messages[cut])));
    }
    let provisional = cut;
    if provisional == prefix && kept_tokens <= keep_recent_tokens {
        // The whole unprotected history fits within the retention target.
        return None;
    }

    let active_start = if mode == BoundaryMode::AllowToolRounds {
        messages
            .iter()
            .rposition(|message| message.role == Role::Assistant && !is_tool_round(message))
            .map_or(0, |closed| closed + 1)
    } else {
        messages.len()
    };
    let first = min_end.max(prefix.saturating_add(1));
    let after_provisional = provisional.saturating_add(1);
    // The retention target is a goal, not a promise. If no candidate at or
    // before it is safe, use the first safe later boundary. Only validate one
    // candidate at a time: the tool-group guards scan the history.
    (first..after_provisional.min(messages.len()))
        .rev()
        .chain(first.max(after_provisional)..messages.len())
        .find_map(|end| {
            let boundary = if is_kept_boundary(&messages[end]) {
                CutBoundary::User
            } else if end > active_start
                && is_tool_round(&messages[end])
                && is_result_only(&messages[end - 1])
            {
                if !completed_left_round(messages, end, active_start)
                    || !tool_round_partitions_are_whole(messages, prefix, end)
                {
                    return None;
                }
                CutBoundary::ToolRound
            } else {
                return None;
            };
            (preserve_tool_groups(messages, end, prefix) == end
                && preserve_open_tail(messages, end, prefix) == end)
                .then_some(CutPlan {
                    start: prefix,
                    end,
                    boundary,
                })
        })
}

/// The cut of an SDK run's compaction made while its session waits on a tool batch: it ends at
/// `end` (the position of that batch's assistant message), so the batch and everything after it
/// stay raw for the host to draw once the batch is complete. `None` when nothing after the
/// goal comes before the batch.
pub(crate) fn select_cut_before(
    messages: &[Message],
    protected_prefix: usize,
    end: usize,
) -> Option<CutPlan> {
    let prefix = protected_floor(messages, protected_prefix);
    (end > prefix && end <= messages.len()).then_some(CutPlan {
        start: prefix,
        end,
        boundary: CutBoundary::ToolRound,
    })
}

/// The cut of a restarted run's summary: everything after the goal, the last tool results
/// included, so that nothing raw is left for a session that is given user input only. It is
/// refused while any call has no result, whatever the rest of the history looks like.
pub(crate) fn select_whole_cut(messages: &[Message], protected_prefix: usize) -> Option<CutPlan> {
    let prefix = protected_floor(messages, protected_prefix);
    let answered: HashSet<&String> = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id),
            _ => None,
        })
        .collect();
    let all_answered =
        messages
            .iter()
            .flat_map(|message| &message.content)
            .all(|block| match block {
                ContentBlock::ToolUse { id, .. } => answered.contains(id),
                _ => true,
            });
    (messages.len() > prefix && all_answered).then_some(CutPlan {
        start: prefix,
        end: messages.len(),
        boundary: CutBoundary::ToolRound,
    })
}

fn is_tool_round(message: &Message) -> bool {
    message.role == Role::Assistant
        && message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
}

fn is_result_only(message: &Message) -> bool {
    message.role == Role::User
        && !message.content.is_empty()
        && message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

fn completed_left_round(messages: &[Message], end: usize, active_start: usize) -> bool {
    let active = &messages[active_start..end];
    let Some(left) = active.iter().rposition(|message| !is_result_only(message)) else {
        return false;
    };
    if !is_tool_round(&active[left]) {
        return false;
    }
    let calls: HashSet<_> = active[left]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    let results: HashSet<_> = active[left + 1..]
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id),
            _ => None,
        })
        .collect();
    calls == results
}

/// For a tool-round boundary, prove each result in the slice and tail belongs
/// to one earlier call in its own partition. An ID may have multiple results
/// but may not name multiple calls, including in the protected prefix.
fn tool_round_partitions_are_whole(messages: &[Message], prefix: usize, end: usize) -> bool {
    let mut calls = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        let partition = if index < prefix {
            0
        } else if index < end {
            1
        } else {
            2
        };
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    if calls.insert(id, partition).is_some() {
                        return false;
                    }
                }
                ContentBlock::ToolResult { tool_call_id, .. }
                    if partition != 0 && calls.get(tool_call_id) != Some(&partition) =>
                {
                    return false;
                }
                _ => {}
            }
        }
    }
    true
}

fn protected_floor(messages: &[Message], protected_prefix: usize) -> usize {
    let configured = protected_prefix.min(messages.len());
    // 最初の User は監査可能なゴールとして残す。
    let goal_floor = messages
        .iter()
        .position(is_kept_boundary)
        .map_or(0, |index| index.saturating_add(1));
    configured.max(goal_floor).min(messages.len())
}

fn preserve_tool_groups(messages: &[Message], cut: usize, prefix: usize) -> usize {
    let mut adjusted = cut;
    for (use_index, message) in messages.iter().enumerate() {
        for block in &message.content {
            let ContentBlock::ToolUse { id, .. } = block else {
                continue;
            };
            let mut last_index = use_index;
            for (result_index, result_message) in messages.iter().enumerate() {
                if result_message.content.iter().any(|result| {
                    matches!(result, ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == id)
                }) {
                    last_index = last_index.max(result_index);
                }
            }
            if use_index < adjusted && last_index >= adjusted {
                adjusted = use_index.max(prefix);
            }
        }
    }
    adjusted
}

fn preserve_open_tail(messages: &[Message], cut: usize, prefix: usize) -> usize {
    let final_index = messages.len().checked_sub(1);
    let mut adjusted = cut;
    for (use_index, message) in messages.iter().enumerate() {
        for block in &message.content {
            let ContentBlock::ToolUse { id, .. } = block else {
                continue;
            };
            let result_indices = messages.iter().enumerate().filter_map(|(index, candidate)| {
                candidate
                    .content
                    .iter()
                    .any(|result| {
                        matches!(result, ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == id)
                    })
                    .then_some(index)
            });
            let mut found_result = false;
            let mut result_is_final = false;
            for result_index in result_indices {
                found_result = true;
                result_is_final |= Some(result_index) == final_index;
            }
            if !found_result || result_is_final {
                adjusted = adjusted.min(use_index.max(prefix));
            }
        }
    }
    adjusted
}

fn is_kept_boundary(message: &Message) -> bool {
    message.role == Role::User && matches!(message.content.first(), Some(ContentBlock::Text { .. }))
}

#[cfg(test)]
mod tests {
    use providers::{ContentBlock, Message, Role, ToolResultContent};

    use super::{BoundaryMode, CutBoundary, CutPlan};
    use crate::compaction::estimator::estimate_tokens;

    fn text(role: Role, value: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: value.to_string(),
            }],
        }
    }

    fn tool_use(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: "read".to_string(),
                input: serde_json::json!({ "path": "/tmp/input" }),
            }],
        }
    }

    fn tool_results(ids: &[&str]) -> Message {
        Message {
            role: Role::User,
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolResult {
                    tool_call_id: (*id).to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "result".to_string(),
                    }],
                    is_error: false,
                })
                .collect(),
        }
    }

    fn message_tokens(message: &Message) -> u64 {
        estimate_tokens(std::slice::from_ref(message))
    }

    fn select_cut(messages: &[Message], keep: u64, prefix: usize) -> Option<CutPlan> {
        super::select_cut(messages, keep, prefix, BoundaryMode::UserOnly, 0)
    }

    // Given: a history that ends in a tool round whose results the host holds, one whose last
    //        call has no result, one with only the protected prefix, and one that is empty
    // When: the cut of a restarted run's summary is selected
    // Then: the whole history after the protected prefix is cut, results included, while a
    //       call without a result, or nothing after the prefix, is no cut at all
    #[test]
    fn a_restart_summary_cut_takes_the_whole_history_only_once_every_call_has_its_result() {
        let answered = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            tool_use("a"),
            tool_results(&["a"]),
            tool_use("b"),
            tool_results(&["b"]),
        ];
        assert_eq!(
            super::select_whole_cut(&answered, 1),
            Some(CutPlan {
                start: 2,
                end: answered.len(),
                boundary: CutBoundary::ToolRound,
            })
        );
        assert_eq!(
            super::select_whole_cut(&answered[..5], 1),
            None,
            "the last call has no result"
        );
        assert_eq!(super::select_whole_cut(&answered[..2], 1), None);
        assert_eq!(super::select_whole_cut(&[], 0), None);
    }

    // Given: 保護 prefix と古い会話と直近会話 / When: tail から直近予算を確保 / Then: prefix 後から直近会話前までを切る
    #[test]
    fn walks_backward_and_preserves_protected_prefix() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "old question"),
            text(Role::Assistant, "old answer"),
            text(Role::User, "recent question"),
            text(Role::Assistant, "recent answer"),
        ];
        let keep = message_tokens(&messages[3]).saturating_add(message_tokens(&messages[4]));

        let plan = select_cut(&messages, keep, 1).expect("old conversation is compactable");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: 予算境界が ToolResult 直前に来る履歴 / When: cut point を選択 / Then: matching ToolUse まで kept region を広げる
    #[test]
    fn kept_tool_result_keeps_matching_tool_use() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledged"),
            text(Role::User, "tool request"),
            tool_use("call-1"),
            tool_results(&["call-1"]),
            text(Role::Assistant, "done"),
        ];
        let keep = message_tokens(&messages[5]).saturating_add(message_tokens(&messages[6]));

        let plan = select_cut(&messages, keep, 1).expect("old user message is compactable");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: 予算境界が ToolUse 後かつ結果前に来る履歴 / When: cut point を選択 / Then: ToolUse と全 ToolResult を kept region に置く
    #[test]
    fn kept_tool_use_keeps_all_tool_results() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledged"),
            text(Role::User, "tool request"),
            tool_use("call-1"),
            tool_results(&["call-1"]),
            text(Role::Assistant, "done"),
        ];
        let keep = message_tokens(&messages[5])
            .saturating_add(message_tokens(&messages[6]))
            .saturating_sub(1);

        let plan = select_cut(&messages, keep, 1).expect("old user message is compactable");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: ToolResult が予算境界の次メッセージ / When: cut point を選択 / Then: ToolResult 直前を避けて ToolUse の Assistant 境界を使う
    #[test]
    fn never_cuts_directly_before_tool_result_message() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledged"),
            text(Role::User, "tool request"),
            tool_use("call-1"),
            tool_results(&["call-1"]),
            text(Role::Assistant, "done"),
        ];
        let keep = message_tokens(&messages[5]).saturating_add(message_tokens(&messages[6]));

        let plan = select_cut(&messages, keep, 1).expect("a safe boundary exists");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: tail の ToolUse に結果がまだない履歴 / When: keep budget 0 で cut point を選択 / Then: open ToolUse は kept region に残す
    #[test]
    fn open_tool_use_at_tail_always_stays_kept() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledged"),
            text(Role::User, "tool request"),
            tool_use("call-open"),
        ];

        let plan = select_cut(&messages, 0, 1).expect("old user message is compactable");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: tail の ToolUse と final ToolResult / When: keep budget 0 で cut point を選択 / Then: open turn 全体を kept region に残す
    #[test]
    fn final_tool_result_pair_always_stays_kept() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledged"),
            text(Role::User, "tool request"),
            tool_use("call-final"),
            tool_results(&["call-final"]),
        ];

        let plan = select_cut(&messages, 0, 1).expect("old user message is compactable");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: prefix 後の全メッセージを覆う keep budget / When: cut point を選択 / Then: compactable range はない
    #[test]
    fn returns_none_when_budget_covers_all_unprotected_messages() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "question"),
            text(Role::Assistant, "answer"),
        ];
        let keep = message_tokens(&messages[1]).saturating_add(message_tokens(&messages[2]));

        assert_eq!(select_cut(&messages, keep, 1), None);
    }

    // Given: a single complete user-assistant turn after the system prompt
    // When: no recent-token tail is requested
    // Then: compaction does not leave the assistant answer orphaned
    #[test]
    fn keep_region_never_starts_with_orphaned_assistant() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "answer"),
        ];

        assert_eq!(select_cut(&messages, 0, 1), None);
    }

    // Given: a goal turn followed by an older and a recent complete turn
    // When: the recent turn is retained
    // Then: the initial user goal remains outside the compacted range
    #[test]
    fn first_user_goal_is_protected_from_compaction() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledgement"),
            text(Role::User, "old question"),
            text(Role::Assistant, "old answer"),
            text(Role::User, "recent question"),
            text(Role::Assistant, "recent answer"),
        ];
        let keep = message_tokens(&messages[5]).saturating_add(message_tokens(&messages[6]));

        let plan = select_cut(&messages, keep, 1).expect("old turn is compactable");

        assert!(plan.start > 1, "the first user goal must be protected");
        assert_eq!(messages[plan.end].role, Role::User);
    }

    // Given: 1 ToolUse に複数 ToolResult message / When: 境界が結果群に入る / Then: tool group 全体を kept region に置く
    #[test]
    fn multi_result_tool_call_stays_whole() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "goal acknowledged"),
            text(Role::User, "tool request"),
            tool_use("call-many"),
            tool_results(&["call-many"]),
            tool_results(&["call-many"]),
            text(Role::Assistant, "done"),
        ];
        let keep = message_tokens(&messages[6]).saturating_add(message_tokens(&messages[7]));

        let plan = select_cut(&messages, keep, 1).expect("old user message is compactable");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    fn single_goal_turn_with_tool_loop(pairs: usize) -> Vec<Message> {
        let mut messages = vec![text(Role::System, "system"), text(Role::User, "goal")];
        for index in 0..pairs {
            let id = format!("call-{index}");
            messages.push(tool_use(&id));
            messages.push(tool_results(&[&id]));
        }
        messages.push(text(Role::Assistant, &"final answer ".repeat(400)));
        messages
    }

    // Given: a goal, one long tool loop, a final answer larger than the retention target
    // and a follow-up instruction (the #1203 shape)
    // When: no safe boundary exists at or before the target / Then: the follow-up
    // instruction is the cut, so the whole turn is summarized and the instruction kept
    #[test]
    fn follow_up_after_oversized_final_answer_is_the_fallback_cut() {
        let mut messages = single_goal_turn_with_tool_loop(40);
        messages.push(text(Role::User, "follow-up instruction"));
        let last = messages.len() - 1;
        let keep = message_tokens(&messages[last]).saturating_add(1);

        let plan = select_cut(&messages, keep, 1).expect("the follow-up is a safe boundary");

        assert_eq!((plan.start, plan.end), (2, last));
    }

    // Given: harness notices appended after the follow-up instruction
    // When: the fallback picks a boundary / Then: the earliest candidate after the
    // target is used, so the instruction is kept together with the notices
    #[test]
    fn fallback_keeps_the_follow_up_when_notices_follow_it() {
        let mut messages = single_goal_turn_with_tool_loop(5);
        messages.push(text(Role::User, "follow-up instruction"));
        let follow_up = messages.len() - 1;
        messages.push(text(Role::User, "[notice] background task finished"));
        messages.push(text(Role::User, "[notice] file changed"));
        let keep = messages[follow_up..]
            .iter()
            .map(message_tokens)
            .sum::<u64>()
            .saturating_add(1);

        let plan = select_cut(&messages, keep, 1).expect("the follow-up is a safe boundary");

        assert_eq!((plan.start, plan.end), (2, follow_up));
    }

    // Given: [system, goal, oversized answer, follow-up] where the provisional cut
    // lands on the protected floor / When: selecting the cut
    // Then: the follow-up still allows compacting the answer
    #[test]
    fn oversized_answer_directly_after_the_goal_is_compactable() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, &"answer ".repeat(400)),
            text(Role::User, "follow-up instruction"),
        ];
        let keep = message_tokens(&messages[3]).saturating_add(1);

        let plan = select_cut(&messages, keep, 1).expect("the follow-up is a safe boundary");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: a single turn without any later instruction / When: the answer exceeds the
    // target / Then: nothing is compactable, the turn is never cut in the middle
    #[test]
    fn single_turn_without_follow_up_stays_protected() {
        let messages = single_goal_turn_with_tool_loop(3);

        assert_eq!(select_cut(&messages, 1, 1), None);
    }

    // Given: a user text between a tool call and its result, with nothing after it
    // When: the fallback looks for a boundary / Then: that text is not a safe cut
    #[test]
    fn fallback_never_cuts_inside_a_tool_group() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            tool_use("call-1"),
            text(Role::User, "interleaved note"),
            tool_results(&["call-1"]),
            text(Role::Assistant, &"answer ".repeat(400)),
        ];

        assert_eq!(select_cut(&messages, 1, 1), None);
    }

    // Given: a follow-up whose own tool call is still open / When: the fallback selects it
    // Then: the open call stays after the cut
    #[test]
    fn fallback_candidate_before_an_open_tool_call_is_kept_whole() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, &"answer ".repeat(400)),
            text(Role::User, "follow-up instruction"),
            tool_use("call-open"),
        ];
        let keep = message_tokens(&messages[3])
            .saturating_add(message_tokens(&messages[4]))
            .saturating_add(1);

        let plan = select_cut(&messages, keep, 1).expect("the follow-up is a safe boundary");

        assert_eq!((plan.start, plan.end), (2, 3));
    }

    // Given: a safe boundary that leaves the retention target outside the range
    // When: a later follow-up exists as well / Then: the ordinary cut is unchanged
    #[test]
    fn existing_safe_boundary_wins_over_the_fallback() {
        let messages = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "ack"),
            text(Role::User, "old question"),
            text(Role::Assistant, &"old answer ".repeat(400)),
            text(Role::User, "recent question"),
            text(Role::Assistant, "recent answer"),
            text(Role::User, "follow-up instruction"),
        ];
        let keep = message_tokens(&messages[5])
            .saturating_add(message_tokens(&messages[6]))
            .saturating_add(message_tokens(&messages[7]));

        let plan = select_cut(&messages, keep, 1).expect("old turn is compactable");

        assert_eq!((plan.start, plan.end), (2, 5));
    }

    fn in_progress_loop(pairs: usize) -> Vec<Message> {
        let mut messages = single_goal_turn_with_tool_loop(pairs);
        messages.pop();
        messages
    }

    fn keep_from(messages: &[Message], position: usize) -> u64 {
        messages[position..].iter().map(message_tokens).sum()
    }

    fn tool_cut(start: usize, end: usize) -> Option<CutPlan> {
        Some(CutPlan {
            start,
            end,
            boundary: CutBoundary::ToolRound,
        })
    }

    #[test]
    fn tool_round_boundaries_do_not_cross_interruptions_or_outlive_a_final_answer() {
        for (role, expected_before_interruption) in [
            (
                Role::User,
                Some(CutPlan {
                    start: 2,
                    end: 6,
                    boundary: CutBoundary::User,
                }),
            ),
            (Role::System, tool_cut(2, 4)),
        ] {
            let mut messages = in_progress_loop(4);
            messages.insert(6, text(role, "interruption"));
            let cut_from = |messages: &[Message], position| {
                super::select_cut(
                    messages,
                    keep_from(messages, position),
                    1,
                    BoundaryMode::AllowToolRounds,
                    0,
                )
            };

            assert_eq!(cut_from(&messages, 7), expected_before_interruption);
            assert_eq!(cut_from(&messages, 9), tool_cut(2, 9));
            messages.push(text(Role::Assistant, "completed"));
            assert_eq!(
                cut_from(&messages, 9),
                expected_before_interruption.filter(|plan| plan.boundary == CutBoundary::User)
            );
        }
    }

    #[test]
    fn retention_targets_never_cut_the_latest_round_or_split_parallel_results() {
        let mut messages = in_progress_loop(3);
        // A second call in the middle round, with results spanning messages.
        messages[4].content.insert(
            0,
            ContentBlock::Text {
                text: "working".into(),
            },
        );
        messages[4].content.extend(tool_use("parallel").content);
        messages.insert(6, tool_results(&["parallel", "call-1"]));
        assert_eq!(
            super::select_cut(
                &messages,
                keep_from(&messages, 6),
                1,
                BoundaryMode::AllowToolRounds,
                0,
            ),
            tool_cut(2, 4)
        );
        assert_eq!(
            super::select_cut(&messages, 0, 1, BoundaryMode::AllowToolRounds, 0),
            tool_cut(2, 7)
        );
        assert_eq!(
            super::select_cut(
                &messages,
                keep_from(&messages, 2),
                1,
                BoundaryMode::AllowToolRounds,
                0,
            ),
            None
        );
        // Provisional p=2: the first safe boundary is ahead of it.
        assert_eq!(
            super::select_cut(
                &messages,
                keep_from(&messages, 2) - 1,
                1,
                BoundaryMode::AllowToolRounds,
                0,
            ),
            tool_cut(2, 4)
        );
        assert_eq!(
            super::select_cut(&messages[..4], 0, 1, BoundaryMode::AllowToolRounds, 0),
            None
        );
    }

    #[test]
    fn an_unanswered_or_partially_answered_right_round_stays_intact() {
        let mut messages = in_progress_loop(2);
        messages[4].content.extend(tool_use("unanswered").content);
        for len in [5, 6] {
            assert_eq!(
                super::select_cut(&messages[..len], 0, 1, BoundaryMode::AllowToolRounds, 0),
                tool_cut(2, 4)
            );
        }
    }

    #[test]
    fn a_tool_cut_requires_whole_unambiguous_pairs_on_both_sides() {
        let complete = in_progress_loop(2);
        let cut = |messages: &[Message], floor| {
            super::select_cut(messages, 0, floor, BoundaryMode::AllowToolRounds, 0)
        };
        assert_eq!(cut(&complete, 1), tool_cut(2, 4));
        assert_eq!(cut(&complete, 3), None, "floor splits the first pair");

        let mut partial = complete.clone();
        partial[2].content.extend(tool_use("unanswered").content);
        assert_eq!(cut(&partial, 1), None, "left round is incomplete");

        let mut crossed = complete.clone();
        crossed[5].content.extend(tool_results(&["call-0"]).content);
        assert_eq!(cut(&crossed, 1), None, "result crosses boundary");

        let mut orphan = complete.clone();
        orphan[5].content.extend(tool_results(&["orphan"]).content);
        assert_eq!(cut(&orphan, 1), None, "result has no call");

        let mut collision = complete;
        collision[4] = tool_use("call-0");
        collision[5] = tool_results(&["call-0"]);
        assert_eq!(cut(&collision, 1), None, "call ID is reused");
    }

    #[test]
    fn long_in_progress_loop_prefers_nearest_safe_round() {
        let messages = in_progress_loop(1000);
        assert_eq!(messages.len(), 2002);
        let keep = keep_from(&messages, 1001);
        assert_eq!(
            super::select_cut(&messages, keep, 1, BoundaryMode::AllowToolRounds, 0),
            tool_cut(2, 1000)
        );
    }

    #[test]
    fn a_second_cut_advances_or_leaves_the_first_checkpoint_alone() {
        let mut messages = in_progress_loop(3);
        messages.splice(
            2..2,
            [
                text(Role::Assistant, "ack"),
                text(Role::User, "instruction 2"),
            ],
        );
        let first = super::select_cut(
            &messages,
            keep_from(&messages, 6),
            1,
            BoundaryMode::AllowToolRounds,
            0,
        )
        .unwrap();
        assert_eq!(Some(first), tool_cut(2, 6));
        let keep = keep_from(&messages, 6);
        messages.push(tool_use("call-3"));
        messages.push(tool_results(&["call-3"]));
        let select_again = |messages: &[Message], keep| {
            super::select_cut(
                messages,
                keep,
                1,
                BoundaryMode::AllowToolRounds,
                first.end + 1,
            )
        };
        assert_eq!(select_again(&messages, keep), tool_cut(2, 8));

        messages.push(text(Role::Assistant, &"final answer ".repeat(400)));
        let keep = keep_from(&messages, 6);
        assert_eq!(select_again(&messages, keep), None);
        let next_instruction = messages.len();
        messages.push(text(Role::User, "instruction 3"));
        assert_eq!(
            select_again(&messages, keep),
            Some(CutPlan {
                start: first.start,
                end: next_instruction,
                boundary: CutBoundary::User,
            })
        );
    }
}
