//! Tab attention shared by the embedded workbench and the core client: run phases and
//! acknowledgements only, never where they come from.

pub mod ack;

use crate::theme::tokens::ThreadRunPhase;
use egui::Color32;
use egui_dock::TabStyle;
use workbench_protocol::views::{RunPhase, RunSummary, RunWaitingKind};

use crate::theme::tokens::palette;
use ack::AttentionAck;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PaneAttention {
    None,
    Info,
    Error,
}

impl PaneAttention {
    #[must_use]
    pub fn color(self) -> Option<Color32> {
        match self {
            PaneAttention::None => None,
            PaneAttention::Info => Some(palette().INFO),
            PaneAttention::Error => Some(palette().ERROR_FG),
        }
    }
}

#[must_use]
pub const fn thread_phase_attention(phase: ThreadRunPhase) -> PaneAttention {
    match phase {
        ThreadRunPhase::Pending | ThreadRunPhase::Running => PaneAttention::None,
        ThreadRunPhase::Done
        | ThreadRunPhase::Waiting
        | ThreadRunPhase::Idle
        | ThreadRunPhase::Question
        | ThreadRunPhase::Approval
        | ThreadRunPhase::Stopped => PaneAttention::Info,
        ThreadRunPhase::Error => PaneAttention::Error,
    }
}

/// The one place a run's wire state becomes what the GUI shows: the core reports a stopped run
/// as cancelled, and a run that waits is told apart by the reason the core carried (a wait
/// without one stays a plain Waiting) or by an approval, which outranks it.
#[must_use]
pub const fn run_phase(run: &RunSummary) -> ThreadRunPhase {
    match run.phase {
        RunPhase::Pending => ThreadRunPhase::Pending,
        RunPhase::Running => ThreadRunPhase::Running,
        RunPhase::WaitingForApproval => ThreadRunPhase::Approval,
        RunPhase::WaitingForUser => match run.waiting_kind {
            Some(RunWaitingKind::TurnCompleted) => ThreadRunPhase::Idle,
            Some(RunWaitingKind::BlockingQuestions) => ThreadRunPhase::Question,
            Some(RunWaitingKind::ProviderCapacity | RunWaitingKind::ResidentSession) | None => {
                ThreadRunPhase::Waiting
            }
        },
        RunPhase::Done => ThreadRunPhase::Done,
        RunPhase::Failed => ThreadRunPhase::Error,
        RunPhase::Cancelled => ThreadRunPhase::Stopped,
    }
}

pub fn strongest<'a>(acks: impl IntoIterator<Item = &'a AttentionAck>) -> PaneAttention {
    acks.into_iter()
        .filter(|ack| ack.is_unread())
        .map(|ack| thread_phase_attention(ack.phase()))
        .fold(PaneAttention::None, PaneAttention::max)
}

/// egui_dock paints tab titles without accesskit nodes, so the "• " prefix never reaches
/// label-based queries. U+2022 is used because egui's bundled fonts lack U+25CF.
#[must_use]
pub fn tab_title(title: String, attention: PaneAttention) -> egui::WidgetText {
    match attention.color() {
        Some(color) => egui::RichText::new(format!("• {title}"))
            .color(color)
            .into(),
        None => title.into(),
    }
}

#[must_use]
pub fn tab_style(base: &TabStyle, attention: PaneAttention) -> Option<TabStyle> {
    attention
        .color()
        .map(|color| crate::theme::dock::attention_tab_style(base, color))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ack(phase: ThreadRunPhase) -> AttentionAck {
        let mut ack = AttentionAck::default();
        ack.observe(phase).expect("first observation");
        ack
    }

    fn run(phase: RunPhase, waiting_kind: Option<RunWaitingKind>) -> RunSummary {
        RunSummary {
            id: workbench_protocol::ids::RunId::new("run-1").unwrap(),
            thread: workbench_protocol::ids::ThreadId::new("thread-1").unwrap(),
            parent_run: None,
            role: workbench_protocol::views::RunRole::Worker,
            phase,
            waiting_kind,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            context: None,
            revision: workbench_protocol::wire::Revision(1),
        }
    }

    #[test]
    fn core_run_phases_map_to_workbench_attention() {
        for (phase, expected) in [
            (RunPhase::Pending, PaneAttention::None),
            (RunPhase::Running, PaneAttention::None),
            (RunPhase::WaitingForUser, PaneAttention::Info),
            (RunPhase::WaitingForApproval, PaneAttention::Info),
            (RunPhase::Done, PaneAttention::Info),
            (RunPhase::Cancelled, PaneAttention::Info),
            (RunPhase::Failed, PaneAttention::Error),
        ] {
            assert_eq!(
                thread_phase_attention(run_phase(&run(phase, None))),
                expected,
                "{phase:?}"
            );
        }
    }

    // Given: a run the core says waits for the user, with each reason it can carry
    // When: it is mapped for display
    // Then: a finished turn is Idle, a blocking question is a question, no reason is a plain
    //       Waiting, and an approval outranks any reason; the same reason on a run that is not
    //       waiting changes nothing
    #[test]
    fn a_wait_is_told_apart_by_the_reason_the_core_carried() {
        for (phase, kind, expected) in [
            (
                RunPhase::WaitingForUser,
                Some(RunWaitingKind::TurnCompleted),
                ThreadRunPhase::Idle,
            ),
            (
                RunPhase::WaitingForUser,
                Some(RunWaitingKind::BlockingQuestions),
                ThreadRunPhase::Question,
            ),
            (RunPhase::WaitingForUser, None, ThreadRunPhase::Waiting),
            (RunPhase::WaitingForApproval, None, ThreadRunPhase::Approval),
            (
                RunPhase::WaitingForApproval,
                Some(RunWaitingKind::BlockingQuestions),
                ThreadRunPhase::Approval,
            ),
            (
                RunPhase::Running,
                Some(RunWaitingKind::TurnCompleted),
                ThreadRunPhase::Running,
            ),
            (
                RunPhase::Done,
                Some(RunWaitingKind::BlockingQuestions),
                ThreadRunPhase::Done,
            ),
        ] {
            assert_eq!(run_phase(&run(phase, kind)), expected, "{phase:?} {kind:?}");
        }
    }

    // Reading a tab acknowledges what it showed, so a run that went from Idle to a question
    // is unread again: the new reason is a new revision, and the old surface cannot clear it.
    #[test]
    fn a_changed_reason_is_unread_again() {
        let mut ack = ack(ThreadRunPhase::Idle);
        let shown = ack.revision();
        assert!(ack.acknowledge_surface(Some(&shown), Some(true)));
        assert!(!ack.is_unread());
        ack.observe(ThreadRunPhase::Question)
            .expect("next observation");
        assert!(ack.is_unread());
        assert!(
            !ack.acknowledge_surface(Some(&shown), Some(true)),
            "the old surface"
        );
        assert!(ack.is_unread());
    }

    #[test]
    fn strongest_folds_unread_acks_only() {
        // Given: a read failure, a running run and an unread done run
        let mut read = ack(ThreadRunPhase::Error);
        let revision = read.revision();
        assert!(read.acknowledge_surface(Some(&revision), Some(true)));
        let running = ack(ThreadRunPhase::Running);
        let done = ack(ThreadRunPhase::Done);

        // Then: only the unread done run counts, and an unread failure outranks it
        assert_eq!(strongest([&read, &running, &done]), PaneAttention::Info);
        let failed = ack(ThreadRunPhase::Error);
        assert_eq!(strongest([&done, &failed]), PaneAttention::Error);
        assert_eq!(strongest([&read, &running]), PaneAttention::None);
    }

    #[test]
    fn only_flagged_tabs_get_a_dot_and_a_style() {
        assert_eq!(
            tab_title("Conversation".to_owned(), PaneAttention::None).text(),
            "Conversation"
        );
        assert_eq!(
            tab_title("Conversation".to_owned(), PaneAttention::Error).text(),
            "• Conversation"
        );
        let base = TabStyle::default();
        assert!(tab_style(&base, PaneAttention::None).is_none());
        let style = tab_style(&base, PaneAttention::Info).expect("flagged style");
        assert_eq!(style.inactive.text_color, palette().INFO);
    }
}
