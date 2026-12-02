//! Which dock tabs of the core client ask to be looked at, as the embedded workbench
//! flags its conversation and transcript tabs: a run whose phase changed to one a person
//! should read stays flagged until its tab is drawn with the window focused.
use std::collections::BTreeMap;

use crate::theme::tokens::ThreadRunPhase;
use workbench_protocol::ids::ThreadId;
use workbench_protocol::views::{RunPhase, RunSummary};

use super::cache::Cache;
use super::run_tabs::{RunTabId, RunTabs};
use super::shell::CoreTab;
use crate::panes::tab_attention::{
    PaneAttention,
    ack::{AttentionAck, DisplayRevision},
    run_phase, strongest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Surface {
    Conversation,
    Run(RunTabId),
    /// A finished subagent as the Subagents tab lists it, with no run tab of its own. Read
    /// there, or in the run tab of the same run, it is read.
    FinishedBand,
}

impl Surface {
    const fn of(tab: CoreTab) -> Option<Self> {
        match tab {
            CoreTab::Conversation => Some(Self::Conversation),
            CoreTab::Run(id) => Some(Self::Run(id)),
            _ => None,
        }
    }
}

type Key = (Surface, String);

/// A subagent (a run with a parent) that ended: what the Subagents tab lists as finished.
pub fn finished_subagent(run: &RunSummary) -> bool {
    run.parent_run.is_some()
        && matches!(
            run.phase,
            RunPhase::Done | RunPhase::Failed | RunPhase::Cancelled
        )
}

#[derive(Default)]
pub struct TabAttention {
    acks: BTreeMap<Key, AttentionAck>,
}

pub struct Displayed(Vec<(Key, DisplayRevision)>);

impl TabAttention {
    /// Follows the current `root` of the selected `thread` in the Conversation tab and each
    /// run tab's run, the tabs out of the dock too, so a thread selected again keeps what
    /// was read. While the thread's root is not known (its detail is fetched again), what
    /// was read of the thread's conversation is kept.
    pub fn observe(
        &mut self,
        thread: Option<&ThreadId>,
        root: Option<&RunSummary>,
        cache: &Cache,
        run_tabs: &RunTabs,
    ) {
        let mut observed: BTreeMap<Key, ThreadRunPhase> = BTreeMap::new();
        if let Some(root) = root {
            observed.insert(
                (Surface::Conversation, root.id.as_str().to_owned()),
                run_phase(root),
            );
        }
        for (id, tab) in run_tabs.iter() {
            if let Some(run) = cache.runs.get(tab.run.as_str()) {
                observed.insert(
                    (Surface::Run(id), tab.run.as_str().to_owned()),
                    run_phase(run),
                );
            }
        }
        if let Some(thread) = thread {
            for run in cache.runs.values() {
                if &run.thread == thread && finished_subagent(run) {
                    observed.insert(
                        (Surface::FinishedBand, run.id.as_str().to_owned()),
                        run_phase(run),
                    );
                }
            }
        }
        let unresolved = thread.filter(|_| root.is_none());
        self.acks.retain(|key, _| {
            observed.contains_key(key)
                || matches!(
                    (key, unresolved),
                    ((Surface::Conversation, run), Some(thread))
                        if cache.runs.get(run).is_some_and(|run| &run.thread == thread)
                )
                // What was read of another thread's finished subagent is kept for when
                // that thread is selected again; the run working again or going away
                // ends it, so its next end is unread.
                || (key.0 == Surface::FinishedBand
                    && cache.runs.get(&key.1).is_some_and(finished_subagent))
        });
        for (key, phase) in observed {
            let ack = self.acks.entry(key).or_default();
            if ack.observe(phase).is_err() {
                // A fresh lifetime invalidates outstanding tokens if the sequence is exhausted.
                *ack = AttentionAck::default();
                let _ = ack.observe(phase);
            }
        }
    }

    fn acks_of(&self, tab: CoreTab) -> impl Iterator<Item = (&Key, &AttentionAck)> {
        let surface = Surface::of(tab);
        self.acks
            .iter()
            .filter(move |((of, _), _)| Some(*of) == surface)
    }

    pub fn of(&self, tab: CoreTab) -> PaneAttention {
        strongest(self.acks_of(tab).map(|(_, ack)| ack))
    }

    /// The phase a run tab follows and whether it is unread, for the badge on top of the
    /// tab as the embedded workbench draws it on its transcript tabs.
    pub fn run_phase(&self, id: RunTabId) -> Option<(ThreadRunPhase, bool)> {
        self.acks_of(CoreTab::Run(id))
            .next()
            .map(|(_, ack)| (ack.phase(), ack.is_unread()))
    }

    /// What `tab` shows, before it is drawn. A run tab also shows the finished subagent
    /// the Subagents tab lists, so reading it reads that too once its text is there to read
    /// (`loaded` says so of a run); the other way round does not hold.
    pub fn displayed(&self, tab: CoreTab, loaded: impl Fn(&str) -> bool) -> Displayed {
        let mut shown: Vec<_> = self
            .acks_of(tab)
            .map(|(key, ack)| (key.clone(), ack.revision()))
            .collect();
        if matches!(tab, CoreTab::Run(_)) {
            let band: Vec<_> = shown
                .iter()
                .filter_map(|((_, run), _)| {
                    if !loaded(run) {
                        return None;
                    }
                    let key = (Surface::FinishedBand, run.clone());
                    self.acks.get(&key).map(|ack| (key, ack.revision()))
                })
                .collect();
            shown.extend(band);
        }
        Displayed(shown)
    }

    /// What the Subagents tab shows of the finished subagent `run` when its text is drawn.
    pub fn displayed_finished(&self, run: &str) -> Displayed {
        let key = (Surface::FinishedBand, run.to_owned());
        Displayed(
            self.acks
                .get(&key)
                .map(|ack| (key, ack.revision()))
                .into_iter()
                .collect(),
        )
    }

    /// The end of the finished subagent `run` as the Subagents tab lists it, with whether
    /// it is unread; none for a run that is not finished or not followed.
    pub fn finished(&self, run: &str) -> Option<(ThreadRunPhase, bool)> {
        self.acks
            .get(&(Surface::FinishedBand, run.to_owned()))
            .map(|ack| (ack.phase(), ack.is_unread()))
    }

    /// The strongest of what is unread among the finished subagents `runs`, for the closed
    /// list that holds them.
    pub fn finished_attention<'a>(&self, runs: impl IntoIterator<Item = &'a str>) -> PaneAttention {
        strongest(
            runs.into_iter()
                .filter_map(|run| self.acks.get(&(Surface::FinishedBand, run.to_owned()))),
        )
    }

    /// Marks what was `displayed` as read; true when that cleared a flag, so the tab is
    /// drawn again without it.
    pub fn acknowledge(&mut self, displayed: Displayed, focused: Option<bool>) -> bool {
        let mut cleared = false;
        for (key, revision) in displayed.0 {
            if let Some(ack) = self.acks.get_mut(&key) {
                let unread = ack.is_unread();
                cleared |= ack.acknowledge_surface(Some(&revision), focused) && unread;
            }
        }
        cleared
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::run_tabs::RunPane;
    use egui_dock::DockState;
    use workbench_protocol::ids::RunId;
    use workbench_protocol::views::{RunPhase, RunRole};
    use workbench_protocol::wire::Revision;

    fn run(id: &str, thread: &str, parent: Option<&str>, phase: RunPhase) -> RunSummary {
        RunSummary {
            id: RunId::new(id).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            parent_run: parent.map(|parent| RunId::new(parent).unwrap()),
            role: RunRole::Orchestrator,
            context: None,
            phase,
            waiting_kind: None,
            revision: Revision(1),
        }
    }

    fn cache(runs: &[RunSummary]) -> Cache {
        let mut cache = Cache::default();
        for run in runs {
            cache.runs.insert(run.id.as_str().to_owned(), run.clone());
        }
        cache
    }

    fn read(attention: &mut TabAttention, tab: CoreTab) -> bool {
        let displayed = attention.displayed(tab, |_| true);
        attention.acknowledge(displayed, Some(true))
    }

    #[test]
    fn a_new_root_is_flagged_again_after_the_old_one_was_read() {
        // Given: a finished root that was read
        let one = run("run-1", "thr-1", None, RunPhase::Done);
        let two = run("run-2", "thr-2", None, RunPhase::Done);
        let cache = cache(&[one.clone(), two.clone()]);
        let tabs = RunTabs::default();
        let mut attention = TabAttention::default();
        attention.observe(Some(&one.thread), Some(&one), &cache, &tabs);
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::Info);
        assert!(read(&mut attention, CoreTab::Conversation));
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::None);

        // When: the conversation follows another root
        attention.observe(Some(&two.thread), Some(&two), &cache, &tabs);

        // Then: its phase is unread
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::Info);
        assert_eq!(attention.of(CoreTab::Diff), PaneAttention::None);
    }

    #[test]
    fn a_read_root_stays_read_while_the_thread_root_is_unknown() {
        // Given: thr-1 with a superseded and a current root, the current one read
        let old = run("run-0", "thr-1", None, RunPhase::Done);
        let current = run("run-1", "thr-1", None, RunPhase::Done);
        let other = run("run-2", "thr-2", None, RunPhase::Done);
        let cache = cache(&[old, current.clone(), other]);
        let tabs = RunTabs::default();
        let mut attention = TabAttention::default();
        attention.observe(Some(&current.thread), Some(&current), &cache, &tabs);
        assert!(read(&mut attention, CoreTab::Conversation));

        // When: the thread's root cannot be told for a while, then is known again
        attention.observe(Some(&current.thread), None, &cache, &tabs);
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::None);
        attention.observe(Some(&current.thread), Some(&current), &cache, &tabs);

        // Then: it is still read; another thread's unknown root does not keep it
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::None);
        attention.observe(Some(&ThreadId::new("thr-2").unwrap()), None, &cache, &tabs);
        attention.observe(Some(&current.thread), Some(&current), &cache, &tabs);
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::Info);
    }

    #[test]
    fn a_hidden_run_tab_keeps_what_was_read() {
        // Given: a failed child run whose tab was read
        let mut cache = cache(&[run("run-1a", "thr-1", Some("run-1"), RunPhase::Failed)]);
        let mut tabs = RunTabs::default();
        let id = tabs.open(RunPane {
            thread: ThreadId::new("thr-1").unwrap(),
            run: RunId::new("run-1a").unwrap(),
            name: "child".to_owned(),
            child: true,
        });
        let mut attention = TabAttention::default();
        attention.observe(None, None, &cache, &tabs);
        assert_eq!(attention.of(CoreTab::Run(id)), PaneAttention::Error);
        assert!(read(&mut attention, CoreTab::Run(id)));

        // When: another thread is selected, so the tab leaves the dock
        let mut dock = DockState::new(vec![CoreTab::Run(id)]);
        tabs.sweep(&mut dock, Some(&ThreadId::new("thr-2").unwrap()));
        assert_eq!(tabs.shown().count(), 0);
        attention.observe(None, None, &cache, &tabs);

        // Then: it stays read, and a later phase change flags it again
        assert_eq!(attention.of(CoreTab::Run(id)), PaneAttention::None);
        cache.runs.get_mut("run-1a").expect("run").phase = RunPhase::Done;
        attention.observe(None, None, &cache, &tabs);
        assert_eq!(attention.of(CoreTab::Run(id)), PaneAttention::Info);
    }

    #[test]
    fn acknowledging_needs_focus_and_the_drawn_revision() {
        let mut root = run("run-1", "thr-1", None, RunPhase::WaitingForUser);
        let mut cache = cache(&[root.clone()]);
        let tabs = RunTabs::default();
        let mut attention = TabAttention::default();
        attention.observe(Some(&root.thread), Some(&root), &cache, &tabs);

        let displayed = attention.displayed(CoreTab::Conversation, |_| true);
        assert!(!attention.acknowledge(displayed, None));
        let displayed = attention.displayed(CoreTab::Conversation, |_| true);
        assert!(!attention.acknowledge(displayed, Some(false)));

        let stale = attention.displayed(CoreTab::Conversation, |_| true);
        root.phase = RunPhase::Failed;
        cache.runs.insert("run-1".to_owned(), root.clone());
        attention.observe(Some(&root.thread), Some(&root), &cache, &tabs);
        assert!(!attention.acknowledge(stale, Some(true)));
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::Error);

        assert!(read(&mut attention, CoreTab::Conversation));
        assert!(!read(&mut attention, CoreTab::Conversation));
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::None);
    }

    fn band_view(attention: &TabAttention, runs: &[&str]) -> (PaneAttention, Vec<bool>) {
        let unread = runs
            .iter()
            .map(|run| attention.finished(run).is_some_and(|(_, unread)| unread))
            .collect();
        (attention.finished_attention(runs.iter().copied()), unread)
    }

    fn read_band(attention: &mut TabAttention, run: &str, focused: Option<bool>) -> bool {
        let displayed = attention.displayed_finished(run);
        attention.acknowledge(displayed, focused)
    }

    // Given: a thread with a done, a failed and a stopped subagent, none with a tab, and
    //        a running one
    // When: the selected thread is followed
    // Then: each finished one is followed with how it ended and unread, the running one is
    //       not, and the strongest of them (a failure) is what the closed list shows
    #[test]
    fn a_finished_subagent_without_a_tab_is_unread_with_how_it_ended() {
        let cache = cache(&[
            run("run-1d", "thr-1", Some("run-1"), RunPhase::Done),
            run("run-1f", "thr-1", Some("run-1"), RunPhase::Failed),
            run("run-1s", "thr-1", Some("run-1"), RunPhase::Cancelled),
            run("run-1r", "thr-1", Some("run-1"), RunPhase::Running),
        ]);
        let mut attention = TabAttention::default();
        attention.observe(
            Some(&ThreadId::new("thr-1").unwrap()),
            None,
            &cache,
            &RunTabs::default(),
        );
        let phase = |run| attention.finished(run).map(|(phase, _)| phase);
        assert_eq!(phase("run-1d"), Some(ThreadRunPhase::Done));
        assert_eq!(phase("run-1f"), Some(ThreadRunPhase::Error));
        assert_eq!(phase("run-1s"), Some(ThreadRunPhase::Stopped));
        assert_eq!(phase("run-1r"), None);
        let all = ["run-1d", "run-1f", "run-1s"];
        assert_eq!(band_view(&attention, &all).0, PaneAttention::Error);
        assert_eq!(band_view(&attention, &["run-1d"]).0, PaneAttention::Info);
    }

    // Given: three finished subagents, all unread
    // When: the list is shown or drawn without reading, then read when the window has no
    //       focus, the focus is unknown, a stale revision is used, then really read
    // Then: nothing is cleared until the text is read with the focus and the current
    //       revision; reading one clears that one only, and the list's mark stays while
    //       another is unread and goes with the last; the ends stay known throughout
    #[test]
    fn reading_one_finished_subagent_clears_only_its_mark() {
        let cache = cache(&[
            run("run-1d", "thr-1", Some("run-1"), RunPhase::Done),
            run("run-1f", "thr-1", Some("run-1"), RunPhase::Failed),
            run("run-1s", "thr-1", Some("run-1"), RunPhase::Cancelled),
        ]);
        let thread = ThreadId::new("thr-1").unwrap();
        let tabs = RunTabs::default();
        let mut attention = TabAttention::default();
        attention.observe(Some(&thread), None, &cache, &tabs);
        let all = ["run-1d", "run-1f", "run-1s"];

        assert!(!read_band(&mut attention, "run-1f", None));
        assert!(!read_band(&mut attention, "run-1f", Some(false)));
        assert_eq!(band_view(&attention, &all).1, [true, true, true]);
        let stale = attention.displayed_finished("run-1f");
        let mut cache = cache;
        cache.runs.get_mut("run-1f").unwrap().phase = RunPhase::Cancelled;
        attention.observe(Some(&thread), None, &cache, &tabs);
        assert!(!attention.acknowledge(stale, Some(true)));

        assert!(read_band(&mut attention, "run-1f", Some(true)));
        assert_eq!(band_view(&attention, &all).1, [true, false, true]);
        assert_eq!(band_view(&attention, &all).0, PaneAttention::Info);
        assert!(read_band(&mut attention, "run-1d", Some(true)));
        assert!(read_band(&mut attention, "run-1s", Some(true)));
        assert_eq!(
            band_view(&attention, &all),
            (PaneAttention::None, vec![false; 3])
        );
        assert_eq!(
            attention.finished("run-1f").map(|(phase, _)| phase),
            Some(ThreadRunPhase::Stopped),
            "how it ended stays after it was read"
        );
    }

    // Given: a finished subagent with a run tab of its own, both unread
    // When: the tab is read while the run's history is not in (for the band), then once it is
    // Then: the tab's own mark clears either way, the band's mark only when the history is in
    #[test]
    fn a_run_tab_reads_the_band_only_when_the_runs_history_is_in() {
        let cache = cache(&[run("run-1a", "thr-1", Some("run-1"), RunPhase::Failed)]);
        let thread = ThreadId::new("thr-1").unwrap();
        let mut tabs = RunTabs::default();
        let tab = tabs.open(RunPane {
            thread: thread.clone(),
            run: RunId::new("run-1a").unwrap(),
            name: String::new(),
            child: true,
        });
        let mut attention = TabAttention::default();
        attention.observe(Some(&thread), None, &cache, &tabs);

        let displayed = attention.displayed(CoreTab::Run(tab), |_| false);
        assert!(attention.acknowledge(displayed, Some(true)));
        assert_eq!(attention.of(CoreTab::Run(tab)), PaneAttention::None);
        assert_eq!(band_view(&attention, &["run-1a"]).1, [true]);

        let displayed = attention.displayed(CoreTab::Run(tab), |_| true);
        assert!(attention.acknowledge(displayed, Some(true)));
        assert_eq!(band_view(&attention, &["run-1a"]).1, [false]);
    }

    // Given: a failed subagent with a run tab of its own, both unread
    // When: the band's mark is read, then the tab's of a second one, then the tab of the first
    // Then: reading the band leaves the tab unread; reading a tab clears the tab and the
    //       band's mark of that run alone
    #[test]
    fn reading_a_run_tab_reads_the_band_but_not_the_other_way_round() {
        let cache = cache(&[
            run("run-1a", "thr-1", Some("run-1"), RunPhase::Failed),
            run("run-1b", "thr-1", Some("run-1"), RunPhase::Done),
        ]);
        let thread = ThreadId::new("thr-1").unwrap();
        let mut tabs = RunTabs::default();
        let pane = |run: &str| RunPane {
            thread: thread.clone(),
            run: RunId::new(run).unwrap(),
            name: String::new(),
            child: true,
        };
        let a = tabs.open(pane("run-1a"));
        let b = tabs.open(pane("run-1b"));
        let mut attention = TabAttention::default();
        attention.observe(Some(&thread), None, &cache, &tabs);

        assert!(read_band(&mut attention, "run-1a", Some(true)));
        assert_eq!(attention.of(CoreTab::Run(a)), PaneAttention::Error);

        assert!(read(&mut attention, CoreTab::Run(b)));
        assert_eq!(attention.of(CoreTab::Run(b)), PaneAttention::None);
        assert_eq!(band_view(&attention, &["run-1b"]).1, [false]);
        assert_eq!(attention.of(CoreTab::Run(a)), PaneAttention::Error);

        let (mut again, mut tabs_again) = (TabAttention::default(), RunTabs::default());
        let a = tabs_again.open(pane("run-1a"));
        again.observe(Some(&thread), None, &cache, &tabs_again);
        assert!(read(&mut again, CoreTab::Run(a)));
        assert_eq!(band_view(&again, &["run-1a"]).1, [false]);
    }

    // Given: a finished subagent of thr-1 that was read
    // When: another thread is selected and thr-1 again, then the run works again and ends again
    // Then: the read stays read over the round trip; the second end is unread, and a token
    //       drawn before it cannot clear it; a run that went away is no longer followed
    #[test]
    fn a_read_end_stays_read_across_threads_and_a_second_end_is_unread() {
        let mut cache = cache(&[
            run("run-1a", "thr-1", Some("run-1"), RunPhase::Done),
            run("run-2a", "thr-2", Some("run-2"), RunPhase::Done),
        ]);
        let (one, two) = (
            ThreadId::new("thr-1").unwrap(),
            ThreadId::new("thr-2").unwrap(),
        );
        let tabs = RunTabs::default();
        let mut attention = TabAttention::default();
        attention.observe(Some(&one), None, &cache, &tabs);
        assert!(read_band(&mut attention, "run-1a", Some(true)));

        attention.observe(Some(&two), None, &cache, &tabs);
        attention.observe(Some(&one), None, &cache, &tabs);
        assert_eq!(band_view(&attention, &["run-1a"]).1, [false]);

        let before = attention.displayed_finished("run-1a");
        cache.runs.get_mut("run-1a").unwrap().phase = RunPhase::Running;
        attention.observe(Some(&one), None, &cache, &tabs);
        assert_eq!(attention.finished("run-1a"), None);
        cache.runs.get_mut("run-1a").unwrap().phase = RunPhase::Done;
        attention.observe(Some(&one), None, &cache, &tabs);
        assert_eq!(band_view(&attention, &["run-1a"]).1, [true]);
        assert!(!attention.acknowledge(before, Some(true)));
        assert_eq!(band_view(&attention, &["run-1a"]).1, [true]);

        cache.runs.remove("run-1a");
        attention.observe(Some(&one), None, &cache, &tabs);
        assert_eq!(attention.finished("run-1a"), None);
    }

    // Given: a subagent that ended and a root that is done, both unread
    // When: the finished subagent is read
    // Then: the Conversation's own flag is untouched
    #[test]
    fn reading_a_finished_subagent_leaves_the_conversation_unread() {
        let root = run("run-1", "thr-1", None, RunPhase::Done);
        let cache = cache(&[
            root.clone(),
            run("run-1a", "thr-1", Some("run-1"), RunPhase::Done),
        ]);
        let mut attention = TabAttention::default();
        attention.observe(Some(&root.thread), Some(&root), &cache, &RunTabs::default());
        assert!(read_band(&mut attention, "run-1a", Some(true)));
        assert_eq!(attention.of(CoreTab::Conversation), PaneAttention::Info);
    }
}
