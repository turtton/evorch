//! The compaction operations the core says are under way, and the ones that ended without a
//! committed row, as the GUI keeps them for its transcripts.
//!
//! An operation is `(run, operation)`. It is running from its first `Running` word (or a
//! snapshot that holds it) to a `Completed` or `DidNotComplete`. The committed row of a
//! successful compaction is the record and takes the card over; a card without such a row is
//! history of nothing, so it goes at the next committed reply of its run or at the run's next
//! compaction operation, and nowhere else: not at the person's next message, another run's
//! row, a row already held or a page of older rows.
//!
//! The time of a running card counts from the first word this client had of the operation,
//! on the [`Clock`], and no later word (more text, a retry, the same start again) moves it.
use std::{collections::BTreeMap, time::Duration};
use web_time::Instant;

use workbench_protocol::{
    ids::{RunId, ThreadId},
    namespaces::conversation::{CompactionLiveState, CompactionLiveView, CompactionPath},
};

use super::tool_activity::Clock;

/// Cards kept besides the running ones. A row that never comes must not keep one forever.
const MAX_ENDED: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Running {
        mode: Option<CompactionPath>,
        preview: String,
        preview_truncated: bool,
    },
    /// The context was replaced; the committed row has not come.
    Completed,
    DidNotComplete,
}

#[derive(Clone)]
pub struct LiveCompaction {
    pub thread: ThreadId,
    pub run: RunId,
    pub operation: String,
    pub phase: Phase,
    seq: u64,
    /// When this client first heard of the operation; none for one it only heard end.
    started: Option<Instant>,
    /// The first word was a snapshot's: the time is counted from its arrival here.
    pub from_snapshot: bool,
    ended: Option<Instant>,
}

impl LiveCompaction {
    pub fn running(&self) -> bool {
        matches!(self.phase, Phase::Running { .. })
    }

    /// While it runs, the time since the first word; after, the time it took. None for an
    /// operation whose start this client never saw.
    pub fn time(&self, now: Instant) -> Option<Duration> {
        let started = self.started?;
        Some(self.ended.unwrap_or(now).saturating_duration_since(started))
    }
}

#[derive(Clone)]
pub struct LiveCompactions {
    clock: Clock,
    cards: BTreeMap<(String, String), LiveCompaction>,
    next_seq: u64,
}

impl Default for LiveCompactions {
    fn default() -> Self {
        Self::with_clock(Clock::default())
    }
}

impl LiveCompactions {
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            clock,
            cards: BTreeMap::new(),
            next_seq: 0,
        }
    }

    pub fn now(&self) -> Instant {
        self.clock.now()
    }

    /// A word of the core about an operation: an event, or a snapshot's item.
    pub fn observe(&mut self, view: CompactionLiveView, from_snapshot: bool) {
        let key = (view.run.to_string(), view.operation.clone());
        let now = self.clock.now();
        if let Some(card) = self.cards.get_mut(&key) {
            match (&card.phase, view.state) {
                // A word after the end changes nothing: the first end stands.
                (Phase::Completed | Phase::DidNotComplete, _) => {}
                (
                    Phase::Running { .. },
                    CompactionLiveState::Running {
                        mode,
                        preview,
                        preview_truncated,
                    },
                ) => {
                    card.phase = Phase::Running {
                        mode,
                        preview,
                        preview_truncated,
                    };
                }
                (Phase::Running { .. }, ended) => {
                    card.phase = ended_phase(ended);
                    card.ended = Some(now);
                }
            }
            return;
        }
        // The run goes on to another operation: what the last one left is over.
        self.cards
            .retain(|(run, _), card| run != &key.0 || card.running());
        let (phase, ended) = match view.state {
            CompactionLiveState::Running {
                mode,
                preview,
                preview_truncated,
            } => (
                Phase::Running {
                    mode,
                    preview,
                    preview_truncated,
                },
                None,
            ),
            ended => (ended_phase(ended), Some(now)),
        };
        self.next_seq += 1;
        let card = LiveCompaction {
            thread: view.thread,
            run: view.run,
            operation: view.operation,
            seq: self.next_seq,
            // An operation first heard of as ended has no known start.
            started: ended.is_none().then_some(now),
            from_snapshot,
            ended,
            phase,
        };
        self.cards.insert(key, card);
        self.trim();
    }

    /// The committed row of this operation is known: it is the record now.
    pub fn committed(&mut self, run: &str, operation: &str) {
        self.cards.remove(&(run.to_owned(), operation.to_owned()));
    }

    /// A reply of `run` was committed: what its compactions left without a row is over.
    pub fn reply_committed(&mut self, run: &str) {
        self.cards
            .retain(|(card_run, _), card| card_run != run || card.running());
    }

    fn trim(&mut self) {
        let mut ended: Vec<_> = self
            .cards
            .iter()
            .filter(|(_, card)| !card.running())
            .map(|(key, card)| (card.seq, key.clone()))
            .collect();
        let excess = ended.len().saturating_sub(MAX_ENDED);
        ended.sort();
        for (_, key) in ended.into_iter().take(excess) {
            self.cards.remove(&key);
        }
    }

    /// The cards to draw, oldest first, among those `keep` accepts.
    pub fn shown(&self, keep: impl Fn(&LiveCompaction) -> bool) -> Vec<&LiveCompaction> {
        let mut shown: Vec<_> = self.cards.values().filter(|card| keep(card)).collect();
        shown.sort_by_key(|card| card.seq);
        shown
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }
}

fn ended_phase(state: CompactionLiveState) -> Phase {
    match state {
        CompactionLiveState::Completed => Phase::Completed,
        _ => Phase::DidNotComplete,
    }
}

impl Phase {
    /// What of the phase changes the height of its card: which phase it is, and how much text.
    pub fn hash_shape(&self, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        match self {
            Self::Running { mode, preview, .. } => (0_u8, mode, preview.len()).hash(hasher),
            Self::Completed => 1_u8.hash(hasher),
            Self::DidNotComplete => 2_u8.hash(hasher),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, SnapshotItem, UiEvent},
        ids::SubscriptionId,
        namespaces::ConversationEvent,
        views::{CommittedMessage, CompactionOrigin, CompactionView, MessageContent, MessageRole},
        wire::{InstanceEpoch, Sequence},
    };

    use super::*;
    use crate::core_client::cache::Cache;

    fn view(run: &str, operation: &str, state: CompactionLiveState) -> CompactionLiveView {
        CompactionLiveView {
            thread: ThreadId::new("thr").unwrap(),
            run: RunId::new(run).unwrap(),
            operation: operation.into(),
            state,
        }
    }

    fn running(mode: Option<CompactionPath>, preview: &str) -> CompactionLiveState {
        CompactionLiveState::Running {
            mode,
            preview: preview.into(),
            preview_truncated: false,
        }
    }

    fn hand_clock() -> (Clock, Arc<AtomicU64>, Instant) {
        let base = Instant::now();
        let offset = Arc::new(AtomicU64::new(0));
        let clock = Clock::from_fn({
            let offset = offset.clone();
            move || base + Duration::from_millis(offset.load(Ordering::SeqCst))
        });
        (clock, offset, base)
    }

    fn cache_with(clock: Clock) -> Cache {
        let mut cache = Cache::default();
        cache.live_compactions = LiveCompactions::with_clock(clock);
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        cache
    }

    fn deliver(cache: &mut Cache, sequence: u64, event: ConversationEvent) {
        let delivered = cache.event(EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            caused_by_request_id: None,
            cursor: EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(sequence),
            },
            event: UiEvent::Conversation(event),
        });
        assert!(delivered);
    }

    fn live(cache: &mut Cache, sequence: u64, run: &str, op: &str, state: CompactionLiveState) {
        deliver(
            cache,
            sequence,
            ConversationEvent::CompactionChanged(view(run, op, state)),
        );
    }

    fn row(run: &str, index: u64, role: MessageRole, operation: Option<&str>) -> CommittedMessage {
        CommittedMessage {
            agent_input: None,
            thread: ThreadId::new("thr").unwrap(),
            run: RunId::new(run).unwrap(),
            index: Sequence(index),
            role,
            content: MessageContent::Inline {
                text: "text".into(),
            },
            tool: None,
            submission_id: None,
            context_len: None,
            compaction: operation.map(|operation| CompactionView {
                origin: CompactionOrigin::Manual,
                tokens_before: 100,
                tokens_after: 10,
                operation: Some(operation.into()),
                context_window_tokens: 200_000,
                threshold_percent: 80,
                range_start: 1,
                range_end: 4,
                checkpoint_id: "ckpt".into(),
                checkpoint_id_truncated: false,
            }),
            presentation: None,
            reminder: None,
        }
    }

    fn commit(cache: &mut Cache, sequence: u64, message: CommittedMessage) {
        deliver(
            cache,
            sequence,
            ConversationEvent::MessageCommitted { message },
        );
    }

    fn phases(cache: &Cache) -> Vec<(String, String, Phase)> {
        cache
            .live_compactions
            .shown(|_| true)
            .iter()
            .map(|card| {
                (
                    card.run.to_string(),
                    card.operation.clone(),
                    card.phase.clone(),
                )
            })
            .collect()
    }

    // Given: a running operation and a clock moved by hand
    // When: its text grows, the same start comes again and a retry replaces the text
    // Then: the time counts from the first word and none of them moves it; the end freezes it,
    //       and a word after the end changes nothing
    #[test]
    fn the_time_counts_from_the_first_word_and_stops_at_the_end() {
        let (clock, offset, base) = hand_clock();
        let mut cards = LiveCompactions::with_clock(clock);
        let at = |ms| base + Duration::from_millis(ms);
        let time = |cards: &LiveCompactions, now| cards.shown(|_| true)[0].time(now);
        cards.observe(view("r", "op", running(None, "")), false);
        offset.store(4_000, Ordering::SeqCst);
        cards.observe(
            view(
                "r",
                "op",
                running(Some(CompactionPath::ModelSummary), "text"),
            ),
            false,
        );
        cards.observe(view("r", "op", running(None, "")), false);
        cards.observe(
            view(
                "r",
                "op",
                running(Some(CompactionPath::ModelSummary), "again"),
            ),
            false,
        );
        assert_eq!(time(&cards, at(4_000)), Some(Duration::from_millis(4_000)));
        assert_eq!(time(&cards, at(9_000)), Some(Duration::from_millis(9_000)));
        offset.store(10_000, Ordering::SeqCst);
        cards.observe(view("r", "op", CompactionLiveState::DidNotComplete), false);
        assert_eq!(
            time(&cards, at(60_000)),
            Some(Duration::from_millis(10_000))
        );
        offset.store(20_000, Ordering::SeqCst);
        cards.observe(view("r", "op", running(None, "late")), false);
        cards.observe(view("r", "op", CompactionLiveState::Completed), false);
        assert_eq!(cards.shown(|_| true)[0].phase, Phase::DidNotComplete);
    }

    // Given: an operation first heard of from a snapshot, and one first heard of as ended
    // Then: the first counts from its arrival here and says so; the second has no time
    #[test]
    fn a_snapshot_start_counts_from_its_arrival_and_an_unseen_start_has_no_time() {
        let (clock, offset, base) = hand_clock();
        let mut cards = LiveCompactions::with_clock(clock);
        offset.store(500, Ordering::SeqCst);
        cards.observe(view("r", "seen", running(None, "")), true);
        cards.observe(
            view("q", "unseen", CompactionLiveState::DidNotComplete),
            false,
        );
        let now = base + Duration::from_millis(2_500);
        let shown = cards.shown(|_| true);
        assert!(shown[0].from_snapshot);
        assert_eq!(shown[0].time(now), Some(Duration::from_millis(2_000)));
        assert_eq!(shown[1].time(now), None);
    }

    // Given: a failed operation of a run
    // When: the person's message, another run's reply, a reply the client already held and a
    //       row of an older page come, and then the run's own new reply
    // Then: the card stays through all but the last, which removes it; a running operation of
    //       the run is not removed by its reply
    #[test]
    fn a_failure_stays_until_the_runs_next_new_reply() {
        let mut cache = cache_with(Clock::default());
        cache.history_page(
            "thr",
            workbench_protocol::views::Page {
                items: vec![row("run-a", 1, MessageRole::Assistant, None)],
                next_cursor: None,
                snapshot_revision: workbench_protocol::wire::Revision(1),
            },
            false,
        );
        live(
            &mut cache,
            1,
            "run-a",
            "op-1",
            CompactionLiveState::DidNotComplete,
        );
        commit(&mut cache, 2, row("run-a", 2, MessageRole::User, None));
        commit(&mut cache, 3, row("run-b", 1, MessageRole::Assistant, None));
        commit(&mut cache, 4, row("run-a", 1, MessageRole::Assistant, None));
        cache.history_page(
            "thr",
            workbench_protocol::views::Page {
                items: vec![row("run-a", 0, MessageRole::Assistant, None)],
                next_cursor: None,
                snapshot_revision: workbench_protocol::wire::Revision(1),
            },
            true,
        );
        assert_eq!(phases(&cache).len(), 1);
        live(&mut cache, 5, "run-a", "op-2", running(None, ""));
        assert_eq!(
            phases(&cache)
                .iter()
                .map(|c| c.1.as_str())
                .collect::<Vec<_>>(),
            ["op-2"],
            "the next operation of the run ends what the last one left"
        );
        commit(&mut cache, 6, row("run-a", 3, MessageRole::Assistant, None));
        assert_eq!(phases(&cache).len(), 1, "a running operation stays");
        live(
            &mut cache,
            7,
            "run-a",
            "op-2",
            CompactionLiveState::DidNotComplete,
        );
        commit(&mut cache, 8, row("run-a", 4, MessageRole::Assistant, None));
        assert!(cache.live_compactions.is_empty());
    }

    // Given: operations whose success is reported before and after their committed rows
    // When: the events and rows arrive in each order, and once more for an operation
    // Then: the row takes the card over whichever comes first, a late word never brings a card
    //       back, and an operation whose row has not come is kept as completed
    #[test]
    fn the_committed_row_takes_the_card_over_in_either_order() {
        let mut cache = cache_with(Clock::default());
        live(&mut cache, 1, "r", "first", running(None, ""));
        live(&mut cache, 2, "r", "first", CompactionLiveState::Completed);
        assert_eq!(phases(&cache)[0].2, Phase::Completed);
        commit(
            &mut cache,
            3,
            row("r", 1, MessageRole::Compaction, Some("first")),
        );
        assert!(cache.live_compactions.is_empty());

        commit(
            &mut cache,
            4,
            row("r", 2, MessageRole::Compaction, Some("second")),
        );
        live(&mut cache, 5, "r", "second", running(None, ""));
        live(&mut cache, 6, "r", "second", CompactionLiveState::Completed);
        live(
            &mut cache,
            7,
            "r",
            "first",
            CompactionLiveState::DidNotComplete,
        );
        assert!(cache.live_compactions.is_empty());

        // A page of history that holds the row of a card that is still shown.
        live(&mut cache, 8, "r", "third", CompactionLiveState::Completed);
        cache.history_page(
            "thr",
            workbench_protocol::views::Page {
                items: vec![row("r", 3, MessageRole::Compaction, Some("third"))],
                next_cursor: None,
                snapshot_revision: workbench_protocol::wire::Revision(1),
            },
            false,
        );
        assert!(cache.live_compactions.is_empty());
    }

    // Given: a snapshot item of a running operation
    // When: it is applied, and its row is already known
    // Then: it is a running card, and a snapshot of a known row keeps nothing
    #[test]
    fn a_snapshot_holds_the_running_card_unless_its_row_is_known() {
        let mut cache = cache_with(Clock::default());
        cache.snapshot(SnapshotItem::Compaction(view("r", "op", running(None, ""))));
        assert_eq!(phases(&cache).len(), 1);
        commit(
            &mut cache,
            1,
            row("r", 1, MessageRole::Compaction, Some("known")),
        );
        cache.snapshot(SnapshotItem::Compaction(view(
            "r",
            "known",
            running(None, ""),
        )));
        assert_eq!(phases(&cache).len(), 1);
    }
}
