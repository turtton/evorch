//! The bus supplies preview text, never committed history.
use super::*;
use event_bus::{
    AgentRunPhase, LifecycleEvent as BusLifecycle, MessageEvent, ProviderEvent, RequestPurpose,
    RunActivity,
};
use secret_guard::{PrivateKeyWindow, SecretRedactor};
use std::time::Duration;
use tokio::time::Instant;
use workbench_protocol::limits::MAX_INLINE_MESSAGE_BYTES;

const MAX_BODY_RUNS: usize = 4;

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
    raw: String,
    private_keys: PrivateKeyWindow,
    head_cut: bool,
    pending: bool,
    shown: Option<String>,
}

fn tail(text: &str, bytes: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(bytes))..]
}

impl Draft {
    fn append(&mut self, delta: &str, limit: usize) {
        if self.raw.capacity() == 0 {
            self.raw = String::with_capacity(limit);
        }
        let retained = tail(delta, limit);
        let keep = limit.saturating_sub(delta.len());
        let drop = self
            .raw
            .ceil_char_boundary(self.raw.len().saturating_sub(keep));
        let discarded = drop + (delta.len() - retained.len());
        if discarded > 0 {
            self.private_keys
                .discard_prefix(&self.raw, delta, discarded);
            self.raw.drain(..drop);
            self.head_cut = true;
        }
        self.raw.push_str(retained);
    }

    fn replacement(&mut self, redactor: &SecretRedactor) -> Option<String> {
        let skip = if self.head_cut {
            redactor
                .max_credential_len()
                .max(self.private_keys.visible_from(&self.raw))
        } else {
            0
        };
        let safe = redactor.redact_streaming_after(&self.raw, skip);
        let text = tail(&safe.text, MAX_INLINE_MESSAGE_BYTES);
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
            // prefix but don't publish again without a post-cutoff body delta.
            draft.shown = None;
            draft.pending = false;
        }
    }

    /// Returns whether this boundary needs to clear a previously displayed preview.
    fn observe(&mut self, run: &str, change: Change<'_>, at: Duration, context: usize) -> bool {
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
                if self.open[run].raw.is_empty()
                    && self.open.values().filter(|d| !d.raw.is_empty()).count() >= MAX_BODY_RUNS
                {
                    // Not even a later delta after another run closes can reopen this call.
                    self.open.remove(run);
                    return false;
                }
                let draft = self.open.get_mut(run).unwrap();
                draft.append(delta, MAX_INLINE_MESSAGE_BYTES + context);
                draft.pending |= self.committed_at.get(run).is_none_or(|cut| at > *cut);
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
        if state.composing.observe(
            run,
            change,
            event.meta.monotonic,
            self.activity_redactor.max_credential_len(),
        ) && let Some(summary) = state.models.runs.get(run)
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
            if let Some(text) = draft.replacement(&self.activity_redactor) {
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
        state.observe(run, Change::Append(text), Duration::from_secs(1), 0);
    }

    #[test]
    fn only_nonempty_body_deltas_take_a_slot_and_denied_calls_do_not_reopen() {
        let mut state = Composing::default();
        let open = |state: &mut Composing, id| {
            state.observe(id, Change::Open, Duration::ZERO, 0);
        };
        for id in ["a", "b", "c", "d", "e", "f"] {
            open(&mut state, id);
        }
        append(&mut state, "a", "");
        append(&mut state, "unknown", "no boundary");
        append(&mut state, "e", "first visible");
        assert_eq!(state.open["e"].raw, "first visible");
        for id in ["a", "b", "c"] {
            append(&mut state, id, id);
        }
        append(&mut state, "f", "no slot");
        for id in ["a", "b", "c", "e"] {
            assert!(!state.open[id].raw.is_empty());
        }
        state.observe("a", Change::Close, Duration::from_secs(2), 0);
        append(&mut state, "f", "still ignored");
        assert!(!state.open.contains_key("f"));
        assert!(!state.open.contains_key("unknown"));
        open(&mut state, "f");
        append(&mut state, "f", "next call");
        assert_eq!(state.open["f"].raw, "next call");
    }

    #[test]
    fn text_is_masked_across_fragments_and_across_the_raw_tail_cut() {
        let secret = format!("sk-{}", "Z".repeat(40));
        let redactor = SecretRedactor::with_known_values([secret.clone()]);
        let limit = MAX_INLINE_MESSAGE_BYTES + redactor.max_credential_len();
        let mut draft = Draft::default();
        let (first, last) = secret.split_at(20);
        draft.append("answer ", limit);
        draft.append(first, limit);
        let partial = draft.replacement(&redactor).unwrap();
        assert!(partial.starts_with("answer ") && !partial.contains(first));
        draft.append(last, limit);
        draft.append(" done", limit);
        let masked = draft.replacement(&redactor).unwrap();
        assert!(!masked.contains(first) && !masked.contains(last));
        assert!(masked.starts_with("answer ") && masked.ends_with(" done"));

        // Cut the opening off a credential. Even its unrecognisable suffix must
        // stay out of the published window. The delta is much larger than the cap.
        let after = " ".repeat(limit - 12) + "🙂";
        let huge = format!("{} {secret}{after}", "x".repeat(10 * limit));
        draft.append(&huge, limit);
        assert!(draft.raw.starts_with(&"Z".repeat(8)));
        assert_eq!(draft.raw.len(), limit);
        assert_eq!(draft.raw.capacity(), limit);
        let shown = draft.replacement(&redactor).unwrap();
        assert_eq!(shown.trim_start(), "🙂");
        assert!(shown.len() <= MAX_INLINE_MESSAGE_BYTES);
        draft.append(" νέο", limit);
        assert_eq!(draft.replacement(&redactor).unwrap().trim_start(), "🙂 νέο");
    }

    #[test]
    fn only_correlated_body_fragments_opened_since_invalidation_are_eligible() {
        let mut state = Composing::default();
        state.observe("r", Change::Open, Duration::ZERO, 0);
        append(&mut state, "r", "was live");
        state.invalidate(Duration::from_secs(2));
        state.observe("r", Change::Open, Duration::from_secs(1), 0);
        state.observe(
            "r",
            Change::Append("missing open"),
            Duration::from_secs(3),
            0,
        );
        assert!(state.open.is_empty());
        state.observe("r", Change::Open, Duration::from_secs(3), 0);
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
        state.observe("r", Change::Append("new"), Duration::from_secs(4), 0);
        assert_eq!(state.open["r"].raw, "new");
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
                state.observe("r", Change::Open, Duration::ZERO, 0);
                append(&mut state, "r", "pending");
                let needs_clear = shown.is_some();
                state.open.get_mut("r").unwrap().shown = shown;
                let (run, change) = classify(ending).unwrap();
                assert_eq!(
                    state.observe(run, change, Duration::from_secs(2), 0),
                    needs_clear
                );
                append(&mut state, "r", "ignored retry remainder");
                assert!(state.open.is_empty(), "{ending:?}");
            }
        }
    }
}
