//! The bus supplies preview text, never committed history. The text lives only in
//! this process's memory: it is not stored, checkpointed or sent to the provider.
use super::*;
use event_bus::{
    AgentRunPhase, LifecycleEvent as BusLifecycle, MessageEvent, ProviderEvent, RequestPurpose,
    RunActivity,
};
use std::time::Duration;
use tokio::time::Instant;
use workbench_protocol::limits::MAX_INLINE_MESSAGE_BYTES;

const MAX_BODY_RUNS: usize = 4;
/// Retained text per run: the displayed tail plus room for the next delta.
const WINDOW_BYTES: usize = 2 * MAX_INLINE_MESSAGE_BYTES;

enum Change<'a> {
    Open,
    Append(&'a str),
    Close,
}

fn classify(kind: &EventKind) -> Option<(&str, Change<'_>)> {
    Some(match kind {
        EventKind::Lifecycle(BusLifecycle::RunProgress {
            run_id,
            activity: RunActivity::Model,
            ..
        }) => (run_id, Change::Open),
        EventKind::Message(MessageEvent::MessageDelta {
            run_id: Some(run),
            delta,
        }) => (run, Change::Append(delta)),
        EventKind::Message(
            MessageEvent::MessageCompleted { run_id, .. }
            | MessageEvent::StreamRetried {
                run_id: Some(run_id),
            },
        )
        | EventKind::Lifecycle(
            BusLifecycle::TurnCompleted { run_id, .. }
            | BusLifecycle::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error,
                ..
            },
        )
        | EventKind::Provider(
            ProviderEvent::RequestFailed {
                run_id: Some(run_id),
                purpose: None | Some(RequestPurpose::Agent),
                ..
            }
            | ProviderEvent::FallbackTriggered {
                session_id: run_id, ..
            },
        ) => (run_id, Change::Close),
        _ => return None,
    })
}

#[derive(Default)]
pub(super) struct Composing {
    open: BTreeMap<String, Draft>,
    committed_at: BTreeMap<String, Duration>,
    last_sent: BTreeMap<String, Instant>,
    invalidated_at: Option<Duration>,
}

#[derive(Default)]
struct Draft {
    /// Recent response text, kept only in this process's memory.
    text: String,
    pending: bool,
    shown: Option<String>,
}

fn tail(text: &str, bytes: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(bytes))..]
}

impl Draft {
    /// Keeps a bounded recent window; older text is never needed for display.
    /// Nothing proportional to the delta's size is copied or allocated.
    fn append(&mut self, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        if self.text.capacity() == 0 {
            self.text = String::with_capacity(WINDOW_BYTES);
        }
        if delta.len() > MAX_INLINE_MESSAGE_BYTES {
            // The cut may leave the tail a few bytes short of the limit; earlier
            // text would then show as a fragment before it, not as a continuation.
            self.text.clear();
        } else if self.text.len() + delta.len() > WINDOW_BYTES {
            let keep = self.text.len() - tail(&self.text, MAX_INLINE_MESSAGE_BYTES).len();
            self.text.drain(..keep);
        }
        self.text.push_str(tail(delta, MAX_INLINE_MESSAGE_BYTES));
        true
    }

    fn replacement(&mut self) -> Option<String> {
        let text = tail(&self.text, MAX_INLINE_MESSAGE_BYTES);
        self.pending = false;
        if (text.is_empty() && self.shown.is_none()) || self.shown.as_deref() == Some(text) {
            return None;
        }
        Some(text.to_owned())
    }
}

impl Composing {
    pub(super) fn invalidate(&mut self, at: Duration) {
        *self = Self {
            invalidated_at: Some(at),
            ..Self::default()
        };
    }

    pub(super) fn committed(&mut self, run: &str, at: Duration) {
        self.committed_at.insert(run.to_owned(), at);
        if let Some(draft) = self.open.get_mut(run) {
            // The commit could be for the previous model call. Retain this call's
            // text but do not publish again without a post-cutoff body delta.
            draft.shown = None;
            draft.pending = false;
        }
    }

    /// Returns whether this boundary needs to clear a previously displayed preview.
    fn observe(&mut self, run: &str, change: Change<'_>, at: Duration) -> bool {
        if self.invalidated_at.is_some_and(|cut| at <= cut) {
            return false;
        }
        match change {
            Change::Open => self
                .open
                .insert(run.to_owned(), Draft::default())
                .is_some_and(|draft| draft.shown.is_some()),
            Change::Close => self
                .open
                .remove(run)
                .is_some_and(|draft| draft.shown.is_some()),
            Change::Append(delta) => {
                if delta.is_empty() || !self.open.contains_key(run) {
                    return false;
                }
                if self.open[run].text.is_empty()
                    && self.open.values().filter(|d| !d.text.is_empty()).count() >= MAX_BODY_RUNS
                {
                    // Not even a later delta after another run closes can reopen this call.
                    self.open.remove(run);
                    return false;
                }
                let draft = self.open.get_mut(run).unwrap();
                let changed = draft.append(delta);
                draft.pending |= (changed || draft.shown.is_none())
                    && self.committed_at.get(run).is_none_or(|cut| at > *cut);
                false
            }
        }
    }
}

impl Projection {
    pub(super) fn observe_composing(&self, event: &event_bus::Event) {
        let Some((run, change)) = classify(&event.kind) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if state.composing.observe(run, change, event.meta.monotonic)
            && let Some(summary) = state.models.runs.get(run)
        {
            let clear = ConversationEvent::ComposingChanged {
                thread: summary.thread.clone(),
                run: summary.id.clone(),
                text: None,
            };
            state.publish_composing(clear, self.limits);
        }
    }

    pub(super) fn flush_composing(&self, now: Instant) {
        let mut state = self.state.lock().unwrap();
        let State {
            composing, models, ..
        } = &mut *state;
        composing
            .last_sent
            .retain(|_, last| now.saturating_duration_since(*last) < shell_jobs::OUTPUT_INTERVAL);
        let mut events = Vec::new();
        for (run, draft) in &mut composing.open {
            if !draft.pending || composing.last_sent.contains_key(run) {
                continue;
            }
            let Some(summary) = models.runs.get(run) else {
                continue;
            };
            if let Some(text) = draft.replacement() {
                let event = ConversationEvent::ComposingChanged {
                    thread: summary.thread.clone(),
                    run: summary.id.clone(),
                    text: Some(text.clone()),
                };
                if event.validate().is_ok() {
                    draft.shown = Some(text);
                    composing.last_sent.insert(run.clone(), now);
                    events.push(event);
                }
            }
        }
        for event in events {
            // The same lock covers eligibility and publication, including commits.
            state.publish(UiEvent::Conversation(event), self.limits);
        }
    }
}

impl State {
    fn publish_composing(&mut self, event: ConversationEvent, limits: SubscriptionLimits) {
        if event.validate().is_ok() {
            self.publish(UiEvent::Conversation(event), limits);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use event_bus::ProviderFailureKind;

    fn append(state: &mut Composing, run: &str, text: &str) {
        state.observe(run, Change::Append(text), Duration::from_secs(1));
    }

    #[test]
    fn only_nonempty_body_deltas_take_a_slot_and_denied_calls_do_not_reopen() {
        let mut state = Composing::default();
        let open = |state: &mut Composing, id| {
            state.observe(id, Change::Open, Duration::ZERO);
        };
        for id in ["a", "b", "c", "d", "e", "f"] {
            open(&mut state, id);
        }
        append(&mut state, "a", "");
        append(&mut state, "unknown", "no boundary");
        append(&mut state, "e", "first visible");
        assert_eq!(state.open["e"].text, "first visible");
        for id in ["a", "b", "c"] {
            append(&mut state, id, id);
        }
        append(&mut state, "f", "no slot");
        for id in ["a", "b", "c", "e"] {
            assert!(!state.open[id].text.is_empty());
        }
        state.observe("a", Change::Close, Duration::from_secs(2));
        append(&mut state, "f", "still ignored");
        assert!(!state.open.contains_key("f"));
        assert!(!state.open.contains_key("unknown"));
        open(&mut state, "f");
        append(&mut state, "f", "next call");
        assert_eq!(state.open["f"].text, "next call");
    }

    #[test]
    fn keeps_a_bounded_utf8_safe_recent_window_of_the_response() {
        let mut draft = Draft::default();
        for _ in 0..(8 * MAX_INLINE_MESSAGE_BYTES / 3) {
            assert!(draft.append("é🙂"));
            assert!(draft.text.len() <= WINDOW_BYTES);
            assert_eq!(draft.text.capacity(), WINDOW_BYTES);
        }
        assert!(draft.append("tail"));
        let shown = draft.replacement().unwrap();
        assert!(shown.len() <= MAX_INLINE_MESSAGE_BYTES);
        assert!(shown.len() > MAX_INLINE_MESSAGE_BYTES - 4);
        assert!(shown.ends_with("🙂tail"));
        draft.shown = Some(shown);
        assert!(!draft.append(""));
        assert!(
            draft.replacement().is_none(),
            "an unchanged window is not republished"
        );
    }

    #[test]
    fn a_huge_delta_shows_the_exact_tail_of_the_whole_response_at_fixed_capacity() {
        let expected = |full: &str| {
            full[full.ceil_char_boundary(full.len() - MAX_INLINE_MESSAGE_BYTES)..].to_owned()
        };
        // Each earlier prefix and tail shifts which byte of a 2-, 3- or 4-byte
        // character the cut lands on.
        for earlier in ["", "b", "be", "bef", "before ", "ééé", "🙂🙂🙂"] {
            for (unit, end) in [("é", "end🙂"), ("🙂", "end"), ("€", "é"), ("a", "🙂")] {
                let huge = format!("{}{end}", unit.repeat(8 * 1024 * 1024 / unit.len()));
                let mut draft = Draft::default();
                assert!(draft.append(earlier) || earlier.is_empty());
                assert!(draft.append(&huge));
                assert_eq!(draft.text.capacity(), WINDOW_BYTES);
                let full = format!("{earlier}{huge}");
                let shown = draft.replacement().unwrap();
                assert_eq!(shown, expected(&full), "{earlier:?} {unit:?} {end:?}");
                draft.shown = Some(shown);

                assert!(draft.append(" more"));
                assert_eq!(draft.text.capacity(), WINDOW_BYTES);
                let full = format!("{full} more");
                assert_eq!(draft.replacement().unwrap(), expected(&full));
            }
        }
    }

    #[test]
    fn a_displayed_preview_is_republished_only_on_a_post_commit_delta() {
        let mut state = Composing::default();
        state.observe("r", Change::Open, Duration::ZERO);
        append(&mut state, "r", "first");
        let mark_shown = |draft: &mut Draft| {
            let preview = draft.replacement().unwrap();
            draft.shown = Some(preview);
        };
        mark_shown(state.open.get_mut("r").unwrap());
        state.committed("r", Duration::from_secs(3));
        assert!(state.open["r"].shown.is_none());
        state.observe("r", Change::Append("older"), Duration::from_secs(2));
        assert!(!state.open["r"].pending);
        state.observe("r", Change::Append(" newer"), Duration::from_secs(4));
        let draft = state.open.get_mut("r").unwrap();
        assert!(draft.pending);
        mark_shown(draft);
        assert_eq!(draft.shown.as_deref(), Some("firstolder newer"));
    }

    #[test]
    fn only_correlated_body_fragments_opened_since_invalidation_are_eligible() {
        let mut state = Composing::default();
        state.observe("r", Change::Open, Duration::ZERO);
        append(&mut state, "r", "was live");
        state.invalidate(Duration::from_secs(2));
        state.observe("r", Change::Open, Duration::from_secs(1));
        state.observe("r", Change::Append("missing open"), Duration::from_secs(3));
        assert!(state.open.is_empty());
        state.observe("r", Change::Open, Duration::from_secs(3));
        for event in [
            MessageEvent::MessageDelta {
                run_id: None,
                delta: "unattributed".into(),
            },
            MessageEvent::ReasoningDelta {
                run_id: Some("r".into()),
                delta: "reasoning".into(),
            },
            MessageEvent::ToolCallDelta {
                run_id: Some("r".into()),
                index: 0,
                call_id: None,
                tool_name: None,
                arguments_delta: "arguments".into(),
            },
        ] {
            assert!(classify(&event.into()).is_none());
        }
        state.observe("r", Change::Append("new"), Duration::from_secs(4));
        assert_eq!(state.open["r"].text, "new");
    }

    #[test]
    fn all_terminal_boundaries_drop_pending_text_and_only_clear_if_shown() {
        let run_id = || "r".to_owned();
        let mut endings: Vec<EventKind> = vec![
            MessageEvent::MessageCompleted {
                run_id: run_id(),
                text: String::new(),
            }
            .into(),
            MessageEvent::StreamRetried {
                run_id: Some(run_id()),
            }
            .into(),
            BusLifecycle::TurnCompleted {
                run_id: run_id(),
                context_len: 2,
            }
            .into(),
            ProviderEvent::RequestFailed {
                request_id: "request".into(),
                provider: "provider".into(),
                profile: None,
                protocol: "protocol".into(),
                model: "model".into(),
                streaming: true,
                duration_ms: 5,
                failure: ProviderFailureKind::Transport,
                run_id: Some(run_id()),
                purpose: Some(RequestPurpose::Agent),
                detail: None,
            }
            .into(),
            ProviderEvent::FallbackTriggered {
                from_provider: "old".into(),
                from_model: None,
                to_provider: "new".into(),
                to_model: "new-model".into(),
                logical_model: "model".into(),
                session_id: run_id(),
                failure: ProviderFailureKind::Server,
                request_id: None,
                from_attributes: None,
                to_attributes: None,
            }
            .into(),
        ];
        endings.extend(
            [
                AgentRunPhase::Stopped,
                AgentRunPhase::Done,
                AgentRunPhase::Error,
            ]
            .map(|to| {
                BusLifecycle::AgentRunStateChanged {
                    run_id: run_id(),
                    from: AgentRunPhase::Running,
                    to,
                    reason: None,
                    waiting: None,
                }
                .into()
            }),
        );
        for ending in &endings {
            for shown in [None, Some("previous".into())] {
                let mut state = Composing::default();
                state.observe("r", Change::Open, Duration::ZERO);
                append(&mut state, "r", "pending");
                let needs_clear = shown.is_some();
                state.open.get_mut("r").unwrap().shown = shown;
                let (run, change) = classify(ending).unwrap();
                assert_eq!(
                    state.observe(run, change, Duration::from_secs(2)),
                    needs_clear
                );
                append(&mut state, "r", "ignored retry remainder");
                assert!(state.open.is_empty(), "{ending:?}");
            }
        }
    }
}
