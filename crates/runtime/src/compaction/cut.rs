use providers::{ContentBlock, Message, Role};

use super::estimator::estimate_tokens;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CutPlan {
    pub start: usize,
    pub end: usize,
}

pub(crate) fn select_cut(
    messages: &[Message],
    keep_recent_tokens: u64,
    protected_prefix: usize,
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

    let end = if provisional > prefix {
        settle_cut(messages, provisional, prefix)
    } else {
        None
    }
    .filter(|settled| *settled > prefix)
    .or_else(|| fallback_cut(messages, provisional, prefix))?;
    Some(CutPlan { start: prefix, end })
}

/// Move the provisional cut back to the nearest safe boundary at or before it,
/// so that at least the retention target stays outside the compacted range.
fn settle_cut(messages: &[Message], provisional: usize, prefix: usize) -> Option<usize> {
    let mut cut = provisional;
    loop {
        let previous = cut;
        cut = preserve_tool_groups(messages, cut, prefix);
        cut = preserve_open_tail(messages, cut, prefix);
        if cut == messages.len() || !is_kept_boundary(&messages[cut]) {
            cut = (prefix..cut)
                .rev()
                .find(|index| is_kept_boundary(&messages[*index]))?;
        }
        if cut == previous {
            return Some(cut);
        }
    }
}

/// The retention target is a goal, not a promise: when no safe boundary lies at
/// or before the provisional cut but the unprotected history exceeds it, keep
/// less than the target instead of giving up. The earliest safe user-text
/// boundary after the provisional cut is used so that everything following it
/// (a follow-up instruction and any notices appended after it) is retained.
/// A candidate that the tool-group or open-tail protection would move is not safe.
fn fallback_cut(messages: &[Message], provisional: usize, prefix: usize) -> Option<usize> {
    (provisional.max(prefix.saturating_add(1))..messages.len()).find(|&index| {
        is_kept_boundary(&messages[index])
            && preserve_tool_groups(messages, index, prefix) == index
            && preserve_open_tail(messages, index, prefix) == index
    })
}

fn protected_floor(messages: &[Message], protected_prefix: usize) -> usize {
    let configured = protected_prefix.min(messages.len());
    // AC1 の完全ターン境界と監査可能なゴールを両立するため、最初の User は切らない。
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

    use super::select_cut;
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
}
