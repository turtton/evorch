//! Pure eligibility and in-memory publishing attribution. No push ledger is persisted: a core
//! restart starts every thread's attribution as unknown.
use super::super::diff::{self, ChecksVerdict};
use std::collections::HashMap;
use storage::pull_requests::{PullRequestFacts, PullRequestState};

pub(super) fn eligible_facts(facts: &PullRequestFacts, auto: bool) -> bool {
    facts.state == PullRequestState::Open
        && diff::checks_verdict(facts) == ChecksVerdict::Failing
        && (!auto || !diff::is_pending(Some(facts)))
}

/// In-memory attribution of the heads of the links of each thread. `success` and `consumed` are
/// the thread's: a publishing success is one signal for the thread, whichever of its links
/// adopts it, and only the first adoption after it can use it. The interval and the baseline are
/// each link's own.
#[derive(Default)]
pub(super) struct Attribution {
    threads: HashMap<String, Publishing>,
    baseline_links: std::collections::HashSet<(String, u64)>,
}
#[derive(Default)]
struct Publishing {
    success: u64,
    consumed: u64,
    intervals: HashMap<u64, Interval>,
}
struct Interval {
    head: String,
    seq: u64,
    agent: bool,
}
impl Attribution {
    fn thread(&mut self, thread: &str) -> &mut Publishing {
        self.threads.entry(thread.to_owned()).or_default()
    }
    /// A link was made: it starts unclassified, and its first fetch is a baseline. The thread's
    /// other links, and the signals they consumed, are left alone.
    pub(super) fn linked(&mut self, thread: &str, revision: u64) {
        self.thread(thread).intervals.remove(&revision);
        self.baseline_links.insert((thread.to_owned(), revision));
    }
    /// A link ended: nothing is kept for it.
    pub(super) fn forget(&mut self, thread: &str, revision: u64) {
        if let Some(entry) = self.threads.get_mut(thread) {
            entry.intervals.remove(&revision);
        }
        self.baseline_links.remove(&(thread.to_owned(), revision));
    }
    pub(super) fn seed(&mut self, thread: &str, revision: u64, seq: u64, head: &str) {
        if self.baseline_links.contains(&(thread.to_owned(), revision)) {
            return;
        }
        let entry = self.thread(thread);
        if !entry.intervals.contains_key(&revision) {
            entry.consumed = entry.success;
            entry.intervals.insert(
                revision,
                Interval {
                    seq,
                    head: head.to_owned(),
                    agent: false,
                },
            );
        }
    }
    pub(super) fn succeeded(&mut self, thread: &str) {
        let entry = self.thread(thread);
        entry.success = entry.success.saturating_add(1);
    }
    /// Called only for an accepted fetch, with that fetch's fresh checkout resolution.
    /// Same-head polls retain classification and do not consume the next publishing signal.
    /// A signal serves the first adoption after it in the whole thread: another link that
    /// adopts afterwards finds it consumed.
    pub(super) fn adopt(
        &mut self,
        thread: &str,
        revision: u64,
        seq: u64,
        head: &str,
        local: Option<&str>,
    ) {
        self.baseline_links.remove(&(thread.to_owned(), revision));
        let entry = self.thread(thread);
        if let Some(interval) = entry.intervals.get_mut(&revision) {
            if interval.seq >= seq {
                return;
            }
            if interval.head == head {
                interval.seq = seq;
                return;
            }
        }
        let agent = entry.success > entry.consumed && local == Some(head);
        entry.consumed = entry.success;
        entry.intervals.insert(
            revision,
            Interval {
                head: head.to_owned(),
                seq,
                agent,
            },
        );
    }
    pub(super) fn agent(&self, thread: &str, revision: u64, seq: u64, head: &str) -> bool {
        self.threads.get(thread).is_some_and(|p| {
            p.intervals
                .get(&revision)
                .is_some_and(|i| i.seq == seq && i.head == head && i.agent)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{facts, failing, running};
    use super::*;
    #[test]
    fn failing_display_is_not_auto_eligibility() {
        let mut f = facts(PullRequestState::Open, failing());
        assert!(eligible_facts(&f, true));
        f.checks.extend(running());
        assert!(eligible_facts(&f, false));
        assert!(!eligible_facts(&f, true));
        f.checks = failing();
        f.checks_complete = false;
        assert!(!eligible_facts(&f, true));
        assert!(eligible_facts(&f, false));
        for state in [PullRequestState::Closed, PullRequestState::Merged] {
            f.state = state;
            assert!(!eligible_facts(&f, false));
        }
    }
    #[test]
    fn signal_is_consumed_per_head_not_per_poll_and_never_falls_back_to_saved_local() {
        let mut a = Attribution::default();
        a.succeeded("t");
        a.adopt("t", 1, 1, "a", Some("a"));
        assert!(a.agent("t", 1, 1, "a"));
        // Pending -> complete keeps attribution even if the checkout disappears.
        a.adopt("t", 1, 2, "a", None);
        assert!(a.agent("t", 1, 2, "a"));
        a.adopt("t", 1, 3, "b", Some("b"));
        assert!(!a.agent("t", 1, 3, "b"));
        a.succeeded("t");
        a.adopt("t", 1, 4, "c", None);
        assert!(!a.agent("t", 1, 4, "c"));
        // Resolving it on a later same-head poll cannot rewrite unknown attribution.
        a.adopt("t", 1, 5, "c", Some("c"));
        assert!(!a.agent("t", 1, 5, "c"));
    }
    #[test]
    fn link_relaxation_needs_unconsumed_success_and_a_fresh_matching_head() {
        for local in [None, Some("other"), Some("head")] {
            for success in [false, true] {
                let mut a = Attribution::default();
                if success {
                    a.succeeded("t");
                }
                a.linked("t", 3);
                a.seed("t", 3, 1, "head");
                a.adopt("t", 3, 2, "head", local);
                assert_eq!(a.agent("t", 3, 2, "head"), success && local == Some("head"));
            }
        }
    }
    #[test]
    fn restart_starts_unknown_and_older_adoptions_cannot_replace_newer() {
        let mut a = Attribution::default();
        a.seed("t", 1, 5, "a");
        a.succeeded("t");
        a.adopt("t", 1, 6, "a", Some("a"));
        assert!(!a.agent("t", 1, 6, "a"));
        a.adopt("t", 1, 7, "b", Some("b"));
        assert!(a.agent("t", 1, 7, "b"));
        a.adopt("t", 1, 6, "a", Some("a"));
        assert!(a.agent("t", 1, 7, "b"));
        // A fresh attribution (a core restart) has no history: it reads unknown.
        let mut restarted = Attribution::default();
        restarted.seed("t", 1, 7, "b");
        assert!(!restarted.agent("t", 1, 7, "b"));
    }
}

#[cfg(test)]
mod multi_link_tests {
    use super::*;

    // Given: a thread whose link A consumed a publishing signal
    // When: a second link B is made and adopts its first head without a new signal
    // Then: B is not attributed to the agent, and A's classification is untouched
    #[test]
    fn a_new_link_cannot_reuse_a_signal_another_link_consumed() {
        let mut a = Attribution::default();
        a.linked("t", 1);
        a.succeeded("t");
        a.adopt("t", 1, 1, "a", Some("a"));
        assert!(a.agent("t", 1, 1, "a"));
        a.linked("t", 2);
        a.adopt("t", 2, 1, "b", Some("b"));
        assert!(!a.agent("t", 2, 1, "b"));
        assert!(
            a.agent("t", 1, 1, "a"),
            "the other link keeps its own interval"
        );
    }

    // Given: a signal that nobody consumed before B is linked
    // Then: B's first adoption can use it, as a thread with one link would
    #[test]
    fn a_signal_before_the_link_is_still_usable_by_the_new_link() {
        let mut a = Attribution::default();
        a.linked("t", 1);
        a.succeeded("t");
        a.adopt("t", 1, 1, "a", Some("a"));
        a.succeeded("t");
        a.linked("t", 2);
        a.seed("t", 2, 1, "b");
        a.adopt("t", 2, 2, "b", Some("b"));
        assert!(a.agent("t", 2, 2, "b"));
    }

    // Given: the same signal and two links
    // Then: only the first adoption in the thread gets it
    #[test]
    fn one_signal_attributes_one_adoption_in_the_thread() {
        let mut a = Attribution::default();
        a.linked("t", 1);
        a.succeeded("t");
        a.adopt("t", 1, 1, "a", Some("a"));
        a.succeeded("t");
        a.linked("t", 2);
        a.adopt("t", 1, 2, "a2", Some("a2"));
        a.adopt("t", 2, 1, "b", Some("b"));
        assert!(a.agent("t", 1, 2, "a2"));
        assert!(!a.agent("t", 2, 1, "b"));
    }

    // Given: two links, the second one baseline-only so far
    // Then: ending one forgets only its own interval and baseline
    #[test]
    fn forgetting_a_link_leaves_the_others() {
        let mut a = Attribution::default();
        a.linked("t", 1);
        a.succeeded("t");
        a.adopt("t", 1, 1, "a", Some("a"));
        a.linked("t", 2);
        a.forget("t", 2);
        a.seed("t", 2, 1, "b");
        assert!(a.agent("t", 1, 1, "a"));
        assert!(!a.agent("t", 2, 1, "b"));
    }
}
