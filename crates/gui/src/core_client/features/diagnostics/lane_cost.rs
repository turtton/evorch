//! The cost of the lanes the selected thread opened, added to the thread's own in the
//! conversation's header.
//!
//! A lane is a thread of its own, so its runs are not in the lead's usage. Each lane the
//! cache lists under the selected thread (closed ones too: their cost was incurred) is read
//! with the same `GetThreadUsage` and the same pacing as the thread itself, one lane at a
//! time so a thread with many lanes does not fill the client's queue.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use workbench_protocol::{
    errors::ErrorCode,
    ids::ThreadId,
    namespaces::diagnostics::{GetThreadUsage, ReadOutcome, ThreadUsage, UsageChange, UsageValue},
};

use super::thread_usage::{ThreadUsageState, cost_hint, cost_text};
use super::usage::add;
use crate::core_client::cache::Cache;

/// What the lanes of the selected thread cost, as far as they were read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneCost {
    /// The sum of the lanes already read.
    pub value: UsageValue,
    /// The lanes the thread opened.
    pub lanes: usize,
    /// How many of them were read; the rest make the sum a lower bound.
    pub read: usize,
}

#[derive(Default)]
pub(super) struct LaneCosts {
    lead: Option<ThreadId>,
    /// One read per lane thread. A lane stays once seen, so a lane that is detached later
    /// keeps the cost it already had.
    lanes: BTreeMap<ThreadId, ThreadUsageState>,
}

impl LaneCosts {
    pub(super) fn forget(&mut self) {
        self.lead = None;
        self.lanes.clear();
    }

    /// Follow the selection and the lanes the cache lists under it.
    fn follow(&mut self, lead: Option<&ThreadId>, cache: &Cache) {
        if self.lead.as_ref() != lead {
            self.lanes.clear();
            self.lead = lead.cloned();
        }
        let Some(lead) = lead else {
            return;
        };
        for summary in cache.threads.values() {
            if summary.lead_thread.as_ref() == Some(lead) && !self.lanes.contains_key(&summary.id) {
                let mut state = ThreadUsageState::default();
                state.follow(Some(&summary.id));
                self.lanes.insert(summary.id.clone(), state);
            }
        }
    }

    /// The read to send now: the one in flight asked again, else the first lane due. Only
    /// one lane is in flight at a time. The generation is the lane's read.
    pub(super) fn due(
        &mut self,
        lead: Option<&ThreadId>,
        cache: &Cache,
        now: Instant,
        active: bool,
    ) -> Option<(GetThreadUsage, u64)> {
        self.follow(lead, cache);
        let waiting = self.lanes.values().any(ThreadUsageState::waiting);
        for (lane, state) in &mut self.lanes {
            if state.waiting() != waiting {
                continue;
            }
            if let Some(request) = state.due(Some(lane), cache, now, active) {
                return Some((request, state.generation()));
            }
        }
        None
    }

    pub(super) fn wake_in(&self, now: Instant) -> Option<Duration> {
        self.lanes
            .values()
            .filter_map(|state| state.wake_in(now))
            .min()
    }

    pub(super) fn notice(&mut self, change: &UsageChange) {
        for state in self.lanes.values_mut() {
            state.notice(change);
        }
    }

    pub(super) fn event(&mut self, view: &workbench_protocol::operation::OperationView) {
        for state in self.lanes.values_mut() {
            state.read().event(view);
        }
    }

    pub(super) fn reply(
        &mut self,
        lane: &ThreadId,
        generation: u64,
        outcome: ReadOutcome<ThreadUsage>,
    ) {
        if let Some(state) = self.lanes.get_mut(lane) {
            state.reply(generation, outcome);
        }
    }

    pub(super) fn reject(
        &mut self,
        lane: &ThreadId,
        generation: u64,
        code: ErrorCode,
        message: String,
    ) {
        if let Some(state) = self.lanes.get_mut(lane) {
            state.reject(generation, code, message);
        }
    }

    pub(super) fn cost(&self, lead: &ThreadId) -> LaneCost {
        let mut cost = LaneCost::default();
        if self.lead.as_ref() != Some(lead) {
            return cost;
        }
        for (lane, state) in &self.lanes {
            cost.lanes += 1;
            if let Some(usage) = state.usage(lane) {
                cost.read += 1;
                add(&mut cost.value.totals, &usage.total.totals);
                cost.value.incomplete |= usage.total.incomplete;
            }
        }
        cost
    }
}

/// The text and the hover of the conversation header's total cost: this thread with its
/// subagents, and the lanes it opened. Without lanes it is the thread's alone.
pub(crate) fn total_cost(thread: Option<&UsageValue>, lanes: &LaneCost) -> (String, String) {
    const SCOPE: &str = "Main agent and all of its subagents in this thread";
    if lanes.lanes == 0 {
        return (cost_text(thread), cost_hint(SCOPE, thread));
    }
    let unread = lanes.lanes - lanes.read;
    let mut sum = thread.cloned().unwrap_or_default();
    add(&mut sum.totals, &lanes.value.totals);
    sum.incomplete |= lanes.value.incomplete;
    let nothing_read = thread.is_none() && lanes.read == 0;
    let mut text = if nothing_read {
        cost_text(None)
    } else {
        cost_text(Some(&sum))
    };
    if unread > 0 && !nothing_read && !text.ends_with('*') {
        text.push('*');
    }
    let mut hint = if nothing_read {
        format!("Total cost: {text}")
    } else {
        cost_hint("Total cost", Some(&sum))
    };
    hint.push_str(&format!(
        "\n{SCOPE}: {}\nLanes opened from this thread ({}, closed ones included): {}",
        cost_text(thread),
        lanes.lanes,
        if lanes.read == 0 {
            "$—".to_owned()
        } else {
            cost_text(Some(&lanes.value))
        }
    ));
    if unread > 0 {
        hint.push_str(&format!(
            "\n{unread} lane(s) not read yet; the total is a lower bound."
        ));
    }
    (text, hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::diagnostics::UsageTotals;

    fn value(requests: u64, micro: u64, incomplete: bool) -> UsageValue {
        UsageValue {
            totals: UsageTotals {
                requests,
                recorded_cost_micro_usd: micro,
                ..Default::default()
            },
            incomplete,
        }
    }

    fn lanes(count: usize, read: usize, micro: u64) -> LaneCost {
        LaneCost {
            value: value(read as u64, micro, false),
            lanes: count,
            read,
        }
    }

    // Given: a thread with no lane / When: its total cost is told
    // Then: it is the thread's alone, as before
    #[test]
    fn a_thread_without_lanes_shows_its_own_cost_alone() {
        let (text, hint) = total_cost(Some(&value(4, 2_500_000, false)), &LaneCost::default());
        assert_eq!(text, "$2.50");
        assert!(hint.contains("Main agent and all of its subagents in this thread: $2.50"));
        assert!(!hint.contains("Lanes"));
        assert_eq!(total_cost(None, &LaneCost::default()).0, "$—");
    }

    // Given: a thread and lanes, all read / When: the total is told
    // Then: the lanes are added and the hover splits the thread's and the lanes' share
    #[test]
    fn lanes_are_added_to_the_total_and_split_in_the_hover() {
        let (text, hint) = total_cost(Some(&value(4, 2_500_000, false)), &lanes(2, 2, 1_250_000));
        assert_eq!(text, "$3.75");
        assert!(hint.contains("Total cost: $3.75"), "{hint}");
        assert!(hint.contains("subagents in this thread: $2.50"), "{hint}");
        assert!(
            hint.contains("Lanes opened from this thread (2, closed ones included): $1.25"),
            "{hint}"
        );
        assert!(!hint.contains("not read yet"), "{hint}");
    }

    // Given: a lane not read yet, or a lane whose usage is incomplete
    // When: the total is told
    // Then: the total is marked a lower bound, saying which of the two it is
    #[test]
    fn an_unread_or_incomplete_lane_makes_the_total_a_lower_bound() {
        let (text, hint) = total_cost(Some(&value(4, 2_500_000, false)), &lanes(3, 1, 500_000));
        assert_eq!(text, "$3.00*");
        assert!(hint.contains("2 lane(s) not read yet"), "{hint}");
        assert!(!hint.contains("retention"), "{hint}");

        let mut incomplete = lanes(1, 1, 500_000);
        incomplete.value.incomplete = true;
        let (text, hint) = total_cost(Some(&value(4, 2_500_000, false)), &incomplete);
        assert_eq!(text, "$3.00*");
        assert!(hint.contains("retention"), "{hint}");
        assert!(!hint.contains("not read yet"), "{hint}");

        assert_eq!(total_cost(None, &lanes(2, 0, 0)).0, "$—");
    }
}
