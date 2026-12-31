//! What the sidebar knows of the learning of the threads it shows as Idle or Done: whether the
//! job that learns from a row's root run is in progress, and at which stage, or failed or was
//! interrupted.
//!
//! The core names learning jobs only in a thread's execution (`GetThreadExecution`), which the
//! Subagents tab reads for the selected thread alone. A row of another thread needs the same
//! read, so this model asks for it, once, for each Idle or Done row that is on screen:
//!
//! - Only a row drawn Idle or Done and inside the visible part of the sidebar asks
//!   ([`Learning::want`]); a row of another state, a folded one and one scrolled out of sight
//!   never does.
//! - A `(thread, root)` is asked again only when something says its answer may have changed: the
//!   core's `ThreadExecutionChanged` of that thread, a new root run for the thread, or a new
//!   session replacing the projection. Drawing again asks for nothing, and an answer that failed
//!   is not asked for again until one of those: a read that could not be made is not a learning
//!   that failed, so it shows nothing. It also drops a stage that was in progress, because
//!   nothing says the job still is; a failure already read stays.
//! - At most [`LEARNING_READS_IN_FLIGHT`] reads wait at once, and they have their own count: the
//!   selected thread's detail and its execution, read by their own features, never wait behind
//!   them.
//! - An answer made for a root, a generation or a change that is no longer current is dropped.
//!
//! Of the jobs the core lists for a thread (newest first) only those of the row's root count, and
//! the newest of them decides.
use std::collections::BTreeMap;

use workbench_protocol::{
    commands::ThreadTarget,
    ids::{RunId, ThreadId},
    namespaces::{
        ExecutionQuery, ExecutionReply,
        execution::{LearningStage, ThreadExecution},
    },
    queries::{Query, QueryReply},
};

use super::Outgoing;
use crate::core_client::features::FeatureReply;

/// How many learning reads wait for an answer at once. The connection answers a feature's
/// reads one after the other, so a read behind a few slow ones is late: the few are the bound
/// on that wait for everything queued after them.
pub(in crate::core_client) const LEARNING_READS_IN_FLIGHT: usize = 2;

/// Where the read of one `(thread, root)` stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// Asked for when the row is next drawn Idle or Done.
    Due,
    /// On its way.
    Asked,
    /// Answered, or failed: not asked for again until something changes.
    Settled,
}

#[derive(Debug)]
struct Entry {
    /// The root run of the thread the entry was made for.
    root: RunId,
    /// Changes whenever the entry is made due again, so an answer to an earlier ask is told
    /// from the answer to the current one.
    stamp: u64,
    read: Read,
    /// The newest stage of a learning job from `root`: `None` while no read of this root was
    /// answered, `Some(None)` once one was answered and listed no job from it. Kept while a
    /// newer read is due, and dropped with a new root or session.
    stage: Option<Option<LearningStage>>,
}

/// A read on its way.
#[derive(Debug)]
struct Ask {
    thread: ThreadId,
    root: RunId,
    generation: u64,
    stamp: u64,
}

#[derive(Debug, Default)]
pub(super) struct Learning {
    /// Changes with each session: what was asked in an earlier one is not an answer to this.
    generation: u64,
    stamp: u64,
    entries: BTreeMap<ThreadId, Entry>,
    /// The reads on their way, by tag. Kept across a session, because their answers still
    /// arrive and still take their place in the count.
    asked: BTreeMap<u64, Ask>,
    /// The rows drawn Idle or Done since the last [`Self::send`], in the order they were drawn.
    wanted: Vec<(ThreadId, RunId)>,
}

impl Learning {
    /// A row of `thread` is drawn Idle or Done, in sight, with `root` as its root run.
    pub(super) fn want(&mut self, thread: &ThreadId, root: &RunId) {
        if self
            .entries
            .get(thread)
            .is_none_or(|entry| &entry.root != root)
        {
            self.stamp += 1;
            self.entries.insert(
                thread.clone(),
                Entry {
                    root: root.clone(),
                    stamp: self.stamp,
                    read: Read::Due,
                    stage: None,
                },
            );
        }
        if self.entries[thread].read == Read::Due
            && !self.wanted.iter().any(|(wanted, _)| wanted == thread)
        {
            self.wanted.push((thread.clone(), root.clone()));
        }
    }

    /// Whether the newest learning job of `root`, the root run of `thread`, failed or was
    /// interrupted, as the last answer said.
    pub(super) fn failed(&self, thread: &ThreadId, root: &RunId) -> bool {
        self.stage(thread, root) == Some(LearningStage::Failed)
    }

    /// The stage of the newest learning job of `root`, the root run of `thread`, while that
    /// job is in progress, as the last answer said.
    pub(super) fn in_progress(&self, thread: &ThreadId, root: &RunId) -> Option<LearningStage> {
        self.stage(thread, root)
            .filter(|stage| is_in_progress(*stage))
    }

    fn stage(&self, thread: &ThreadId, root: &RunId) -> Option<LearningStage> {
        self.entries
            .get(thread)
            .filter(|entry| &entry.root == root)
            .and_then(|entry| entry.stage.flatten())
    }

    /// The core says the execution of `thread` changed.
    pub(super) fn changed(&mut self, thread: &ThreadId) {
        if let Some(entry) = self.entries.get_mut(thread) {
            self.stamp += 1;
            entry.stamp = self.stamp;
            entry.read = Read::Due;
        }
    }

    /// A new session replaced the projection: nothing read before is held.
    pub(super) fn reset(&mut self) {
        self.generation += 1;
        self.entries.clear();
        self.wanted.clear();
    }

    /// Asks for what the rows drawn since the last call want, up to the in-flight bound; the
    /// ones left over are wanted again by the next frame.
    pub(super) fn send(&mut self, next_tag: &mut u64, outbox: &mut Vec<Outgoing>) {
        for (thread, root) in std::mem::take(&mut self.wanted) {
            if self.asked.len() >= LEARNING_READS_IN_FLIGHT {
                break;
            }
            let Some(entry) = self
                .entries
                .get_mut(&thread)
                .filter(|entry| entry.root == root && entry.read == Read::Due)
            else {
                continue;
            };
            *next_tag += 1;
            let tag = *next_tag;
            entry.read = Read::Asked;
            self.asked.insert(
                tag,
                Ask {
                    thread: thread.clone(),
                    root,
                    generation: self.generation,
                    stamp: entry.stamp,
                },
            );
            outbox.push(Outgoing::Query(
                tag,
                Query::Execution(ExecutionQuery::GetThreadExecution(ThreadTarget { thread })),
            ));
        }
    }

    pub(super) fn owns(&self, tag: u64) -> bool {
        self.asked.contains_key(&tag)
    }

    /// The answer to the read tagged `tag`.
    pub(super) fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(ask) = self.asked.remove(&tag) else {
            return;
        };
        if ask.generation != self.generation {
            return;
        }
        let Some(entry) = self
            .entries
            .get_mut(&ask.thread)
            .filter(|entry| entry.root == ask.root && entry.stamp == ask.stamp)
        else {
            return;
        };
        entry.read = Read::Settled;
        if let FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::ThreadExecution(
            execution,
        )))) = reply
            && execution.thread == ask.thread
        {
            entry.stage = Some(newest_stage(&execution, &ask.root));
        } else if entry.stage.flatten().is_some_and(is_in_progress) {
            entry.stage = None;
        }
    }
}

fn is_in_progress(stage: LearningStage) -> bool {
    match stage {
        LearningStage::Waiting | LearningStage::Extracting | LearningStage::Reviewing => true,
        LearningStage::Done | LearningStage::Failed => false,
    }
}

/// The stage of the newest job that learns from `root`; the core lists the newest first.
fn newest_stage(execution: &ThreadExecution, root: &RunId) -> Option<LearningStage> {
    execution
        .learning
        .iter()
        .find(|job| &job.source_run == root)
        .map(|job| job.stage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::features::FeatureError;
    use workbench_protocol::namespaces::execution::LearningStageView;

    fn thread(id: &str) -> ThreadId {
        ThreadId::new(id).unwrap()
    }

    fn run(id: &str) -> RunId {
        RunId::new(id).unwrap()
    }

    fn execution(thread_id: &str, jobs: &[(&str, LearningStage)]) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::ThreadExecution(
            Box::new(ThreadExecution {
                thread: thread(thread_id),
                root_run: None,
                goal: None,
                ledger: None,
                learning: jobs
                    .iter()
                    .map(|(source, stage)| LearningStageView {
                        source_run: run(source),
                        stage: *stage,
                    })
                    .collect(),
            }),
        ))))
    }

    /// A model and the pieces `send` needs, with the tag of each ask it made.
    #[derive(Default)]
    struct Bench {
        learning: Learning,
        next_tag: u64,
    }

    impl Bench {
        /// Draws the rows (`(thread, root)`) and sends; returns the `(tag, thread)` asked.
        fn frame(&mut self, rows: &[(&str, &str)]) -> Vec<(u64, String)> {
            for (thread_id, root) in rows {
                self.learning.want(&thread(thread_id), &run(root));
            }
            let mut outbox = Vec::new();
            self.learning.send(&mut self.next_tag, &mut outbox);
            outbox
                .into_iter()
                .map(|outgoing| match outgoing {
                    Outgoing::Query(
                        tag,
                        Query::Execution(ExecutionQuery::GetThreadExecution(target)),
                    ) => (tag, target.thread.as_str().to_owned()),
                    other => panic!("only execution reads are asked: {other:?}"),
                })
                .collect()
        }

        fn answer(&mut self, tag: u64, thread: &str, jobs: &[(&str, LearningStage)]) {
            self.learning.reply(tag, execution(thread, jobs));
        }

        fn failed(&self, thread_id: &str, root: &str) -> bool {
            self.learning.failed(&thread(thread_id), &run(root))
        }

        fn progress(&self, thread_id: &str, root: &str) -> Option<LearningStage> {
            self.learning.in_progress(&thread(thread_id), &run(root))
        }
    }

    // Given: a row answered with each stage a job can be at
    // When: the model is asked whether its learning is in progress
    // Then: waiting, extracting and reviewing are; done and failed are not, and neither is
    //       another root of the thread
    #[test]
    fn only_an_open_job_is_in_progress() {
        for (stage, open) in [
            (LearningStage::Waiting, true),
            (LearningStage::Extracting, true),
            (LearningStage::Reviewing, true),
            (LearningStage::Done, false),
            (LearningStage::Failed, false),
        ] {
            let mut bench = Bench::default();
            let asked = bench.frame(&[("a", "ra")]);
            bench.answer(asked[0].0, "a", &[("ra", stage)]);
            assert_eq!(bench.progress("a", "ra"), open.then_some(stage));
            assert_eq!(bench.progress("a", "other"), None);
        }
    }

    // Given: a row whose learning is extracting
    // When: the execution changes, and the read made for it answers done
    // Then: the stage stays while that read is on its way, and the answer ends it
    #[test]
    fn a_stage_in_progress_stays_until_the_next_answer() {
        let mut bench = Bench::default();
        let asked = bench.frame(&[("a", "ra")]);
        bench.answer(asked[0].0, "a", &[("ra", LearningStage::Extracting)]);
        bench.learning.changed(&thread("a"));
        let again = bench.frame(&[("a", "ra")]);
        assert_eq!(bench.progress("a", "ra"), Some(LearningStage::Extracting));
        bench.answer(again[0].0, "a", &[("ra", LearningStage::Done)]);
        assert_eq!(bench.progress("a", "ra"), None);
    }

    // Given: a row whose learning is extracting and one whose learning failed
    // When: both are read again after a change and both reads are refused
    // Then: nothing says the first job still runs, so its stage goes; the failure stays
    #[test]
    fn a_refused_read_drops_a_stage_in_progress_and_keeps_a_failure() {
        let mut bench = Bench::default();
        for (tag, thread_id) in bench.frame(&[("a", "ra"), ("b", "rb")]) {
            let job = if thread_id == "a" {
                ("ra", LearningStage::Extracting)
            } else {
                ("rb", LearningStage::Failed)
            };
            bench.answer(tag, &thread_id, &[job]);
        }
        bench.learning.changed(&thread("a"));
        bench.learning.changed(&thread("b"));
        for (tag, _) in bench.frame(&[("a", "ra"), ("b", "rb")]) {
            bench
                .learning
                .reply(tag, FeatureReply::Query(Err(FeatureError::new("busy"))));
        }
        assert_eq!(bench.progress("a", "ra"), None);
        assert!(bench.failed("b", "rb"));
    }

    // Given: a Done row
    // When: it is drawn again and again, with and without an answer
    // Then: it is asked for once, and a settled answer is kept, a failed one included
    #[test]
    fn a_row_is_asked_once_and_drawing_again_asks_for_nothing() {
        let mut bench = Bench::default();
        let asked = bench.frame(&[("a", "ra")]);
        assert_eq!(asked.len(), 1);
        assert!(bench.frame(&[("a", "ra")]).is_empty(), "while on its way");
        bench.answer(asked[0].0, "a", &[("ra", LearningStage::Failed)]);
        assert!(bench.failed("a", "ra"));
        for _ in 0..5 {
            assert!(bench.frame(&[("a", "ra")]).is_empty(), "once answered");
        }

        let mut bench = Bench::default();
        let asked = bench.frame(&[("a", "ra")]);
        bench.learning.reply(
            asked[0].0,
            FeatureReply::Query(Err(FeatureError::new("busy"))),
        );
        assert!(
            !bench.failed("a", "ra"),
            "a failed read is no failed learning"
        );
        for _ in 0..5 {
            assert!(
                bench.frame(&[("a", "ra")]).is_empty(),
                "after a failed read"
            );
        }
    }

    // Given: answered rows
    // When: the core says the execution of "a" changed, then "b"'s
    // Then: each is asked for once more, and only when it is drawn again; a thread the model
    //       holds nothing of is not asked for by the event
    #[test]
    fn a_change_of_that_thread_asks_for_it_once_when_it_is_drawn() {
        let mut bench = Bench::default();
        for (tag, thread) in bench.frame(&[("a", "ra"), ("b", "rb")]) {
            bench.answer(tag, &thread, &[]);
        }
        bench.learning.changed(&thread("other"));
        assert!(bench.frame(&[("a", "ra"), ("b", "rb")]).is_empty());

        bench.learning.changed(&thread("a"));
        bench.learning.changed(&thread("a"));
        assert!(bench.frame(&[("b", "rb")]).is_empty(), "a is not drawn");
        let asked = bench.frame(&[("a", "ra"), ("b", "rb")]);
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1, "a");
        assert!(bench.frame(&[("a", "ra")]).is_empty());
    }

    // Given: a row whose read is on its way
    // When: the core says its execution changed before the answer, and the old answer comes
    // Then: the old answer is dropped, and the read made after the change decides
    #[test]
    fn an_answer_older_than_a_change_is_dropped() {
        let mut bench = Bench::default();
        let first = bench.frame(&[("a", "ra")]);
        bench.learning.changed(&thread("a"));
        bench.answer(first[0].0, "a", &[("ra", LearningStage::Failed)]);
        assert!(!bench.failed("a", "ra"));
        let second = bench.frame(&[("a", "ra")]);
        assert_eq!(second.len(), 1, "the read after the change");
        bench.answer(second[0].0, "a", &[("ra", LearningStage::Done)]);
        assert!(!bench.failed("a", "ra"));
    }

    // Given: a failed learning of root "r1", then a new root "r2" of the same thread
    // When: the row is drawn with the new root, and the answer made for the old one arrives late
    // Then: the new root is asked for once, nothing of the old one shows for it, and the late
    //       answer is dropped
    #[test]
    fn a_new_root_is_asked_for_and_a_late_answer_for_the_old_one_is_dropped() {
        let mut bench = Bench::default();
        let old = bench.frame(&[("a", "r1")]);
        bench.answer(old[0].0, "a", &[("r1", LearningStage::Failed)]);
        assert!(bench.failed("a", "r1"));

        let again = bench.frame(&[("a", "r2")]);
        assert_eq!(again.len(), 1);
        assert!(!bench.failed("a", "r1"), "the entry is of r2 now");
        assert!(!bench.failed("a", "r2"));

        let mut bench = Bench::default();
        let stale = bench.frame(&[("a", "r1")]);
        let current = bench.frame(&[("a", "r2")]);
        assert_eq!(current.len(), 1);
        bench.answer(stale[0].0, "a", &[("r2", LearningStage::Failed)]);
        assert!(!bench.failed("a", "r2"), "the answer was for r1's ask");
        bench.answer(current[0].0, "a", &[("r2", LearningStage::Failed)]);
        assert!(bench.failed("a", "r2"));
    }

    // Given: answered rows
    // When: a new session replaces the projection and an answer of the old one arrives
    // Then: nothing is held, each row is asked for once again, and the late answer is dropped
    #[test]
    fn a_new_session_asks_again_and_drops_the_old_answers() {
        let mut bench = Bench::default();
        let old = bench.frame(&[("a", "ra"), ("b", "rb")]);
        bench.answer(old[0].0, "a", &[("ra", LearningStage::Failed)]);
        assert!(bench.failed("a", "ra"));

        bench.learning.reset();
        assert!(!bench.failed("a", "ra"));
        bench.answer(old[1].0, "b", &[("rb", LearningStage::Failed)]);
        assert!(!bench.failed("b", "rb"), "an answer of the old session");

        let again = bench.frame(&[("a", "ra"), ("b", "rb")]);
        assert_eq!(again.len(), 2);
        assert!(bench.frame(&[("a", "ra"), ("b", "rb")]).is_empty());
    }

    // Given: more rows than the bound allows in flight, and the reads held back
    // When: frames are drawn, and then the held reads are answered one by one
    // Then: never more than the bound waits, and every row is asked for exactly once in the end
    #[test]
    fn no_more_than_the_bound_waits_and_every_row_is_asked_once() {
        let mut bench = Bench::default();
        let names: Vec<(String, String)> = (0..7)
            .map(|index| (format!("t{index}"), format!("r{index}")))
            .collect();
        let rows: Vec<(&str, &str)> = names
            .iter()
            .map(|(thread, root)| (thread.as_str(), root.as_str()))
            .collect();
        let mut waiting = bench.frame(&rows);
        assert_eq!(waiting.len(), LEARNING_READS_IN_FLIGHT);
        assert!(
            bench.frame(&rows).is_empty(),
            "the bound holds across frames"
        );
        let mut seen: Vec<String> = waiting.iter().map(|(_, thread)| thread.clone()).collect();
        while let Some((tag, thread)) = waiting.pop() {
            bench.answer(tag, &thread, &[]);
            let more = bench.frame(&rows);
            seen.extend(more.iter().map(|(_, thread)| thread.clone()));
            waiting.extend(more);
            assert!(waiting.len() <= LEARNING_READS_IN_FLIGHT);
        }
        seen.sort();
        assert_eq!(
            seen,
            names
                .iter()
                .map(|(thread, _)| thread.clone())
                .collect::<Vec<_>>()
        );
    }

    // Given: several jobs listed for a thread, among them other roots'
    // When: the newest job of the row's root differs from an older one, or none is of it
    // Then: only the newest job of that root decides
    #[test]
    fn only_the_newest_job_of_the_rows_root_decides() {
        let mut bench = Bench::default();
        let asked = bench.frame(&[("a", "ra")]);
        bench.answer(
            asked[0].0,
            "a",
            &[
                ("other", LearningStage::Failed),
                ("ra", LearningStage::Done),
                ("ra", LearningStage::Failed),
            ],
        );
        assert!(!bench.failed("a", "ra"));
        let asked = bench.frame(&[("b", "rb")]);
        bench.answer(asked[0].0, "b", &[("other", LearningStage::Failed)]);
        assert!(!bench.failed("b", "rb"));
        let asked = bench.frame(&[("c", "rc")]);
        bench.answer(
            asked[0].0,
            "c",
            &[("rc", LearningStage::Failed), ("rc", LearningStage::Done)],
        );
        assert!(bench.failed("c", "rc"));
    }
}
