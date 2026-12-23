//! The bus supplies preview fragments of a response being generated (text, reasoning
//! and tool calls), never committed history. They live only in this process's
//! memory: not stored, checkpointed or sent to the provider, and not masked.
//!
//! One run's fragments become one [`ComposingPreview`] that is replaced as a whole.
//! A committed message or an executing tool card takes over its own part by the
//! rule documented on `ConversationEvent::ComposingChanged`; this module applies the
//! same rule to what it believes a client shows, at the point it publishes the event.
use super::*;
use event_bus::{
    AgentRunPhase, LifecycleEvent as BusLifecycle, MessageEvent, ProviderEvent, RequestPurpose,
    RunActivity,
};
use std::time::Duration;
use tokio::time::Instant;
use workbench_protocol::limits::{MAX_INLINE_MESSAGE_BYTES, MAX_NAME_BYTES};
use workbench_protocol::namespaces::conversation::{
    ComposingPreview, MAX_ARGUMENTS_TAIL_BYTES, MAX_PREPARING_TOOLS, PreparingTool,
    ReasoningPreview,
};
use workbench_protocol::wire::ReceivedBytes;

/// Runs that may hold fragments or a displayed preview at once.
const MAX_BODY_RUNS: usize = 4;

enum Change<'a> {
    Open,
    Text(&'a str),
    Reasoning(&'a str),
    ToolCall {
        index: usize,
        call_id: Option<&'a str>,
        name: Option<&'a str>,
        arguments: &'a str,
    },
    /// The response's reasoning is complete; its committed row follows.
    ReasoningDone,
    /// The response is accepted: its text and every unmatched preview are over.
    ResponseDone,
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
        }) => (run, Change::Text(delta)),
        EventKind::Message(MessageEvent::ReasoningDelta {
            run_id: Some(run),
            delta,
        }) => (run, Change::Reasoning(delta)),
        EventKind::Message(MessageEvent::ToolCallDelta {
            run_id: Some(run),
            index,
            call_id,
            tool_name,
            arguments_delta,
        }) => (
            run,
            Change::ToolCall {
                index: *index,
                call_id: call_id.as_deref(),
                name: tool_name.as_deref(),
                arguments: arguments_delta,
            },
        ),
        EventKind::Message(MessageEvent::ReasoningCompleted { run_id, .. }) => {
            (run_id, Change::ReasoningDone)
        }
        EventKind::Message(MessageEvent::MessageCompleted { run_id, .. }) => {
            (run_id, Change::ResponseDone)
        }
        EventKind::Message(MessageEvent::StreamRetried {
            run_id: Some(run_id),
        })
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

/// What a boundary needs published right away, without waiting for the next tick.
#[derive(Debug, PartialEq)]
enum Immediate {
    Nothing,
    Clear,
    Replace(ComposingPreview),
}

#[derive(Default)]
pub(super) struct Composing {
    open: BTreeMap<String, Draft>,
    /// When a commit last took a part's preview over, per run: fragments at or before
    /// it may belong to the response that was just committed.
    cuts: BTreeMap<String, Cuts>,
    last_sent: BTreeMap<String, Instant>,
    invalidated_at: Option<Duration>,
}

#[derive(Default, Clone, Copy)]
struct Cuts {
    text: Option<Duration>,
    reasoning: Option<Duration>,
}

/// A bounded recent part of a stream. Nothing proportional to a delta's size is copied.
struct Window {
    text: String,
    /// Bytes ever appended, saturating; the window keeps only the end of them.
    total: u64,
    /// The most that is displayed. The window holds up to twice this.
    limit: usize,
}

fn tail(text: &str, bytes: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(bytes))..]
}

impl Window {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            total: 0,
            limit,
        }
    }

    /// Keeps a bounded recent window; older text is never needed for display.
    fn append(&mut self, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        self.total = self.total.saturating_add(delta.len() as u64);
        if self.text.capacity() == 0 {
            self.text = String::with_capacity(2 * self.limit);
        }
        if delta.len() > self.limit {
            // The cut may leave the tail a few bytes short of the limit; earlier
            // text would then show as a fragment before it, not as a continuation.
            self.text.clear();
        } else if self.text.len() + delta.len() > 2 * self.limit {
            let keep = self.text.len() - tail(&self.text, self.limit).len();
            self.text.drain(..keep);
        }
        self.text.push_str(tail(delta, self.limit));
        true
    }

    fn shown(&self) -> &str {
        tail(&self.text, self.limit)
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

struct ToolDraft {
    call_id: Option<String>,
    name: Option<String>,
    /// A name or id that cannot be shown whole: the call is not previewed at all, since
    /// a cut id could never be matched to its card.
    unshowable: bool,
    /// Its card or committed row took over.
    retired: bool,
    arguments: Window,
}

impl ToolDraft {
    fn new() -> Self {
        Self {
            call_id: None,
            name: None,
            unshowable: false,
            retired: false,
            arguments: Window::new(MAX_ARGUMENTS_TAIL_BYTES),
        }
    }

    fn previewable(&self) -> bool {
        self.name.is_some() && !self.unshowable && !self.retired
    }
}

/// An id or name from the first fragment of a call, kept as written and only if it can be
/// shown whole. A value of nothing but whitespace names nothing, so a later fragment may
/// still supply the real one.
fn assign(slot: &mut Option<String>, unshowable: &mut bool, value: Option<&str>) {
    match value {
        Some(value) if slot.is_none() && !value.trim().is_empty() => {
            if value.len() <= MAX_NAME_BYTES {
                *slot = Some(value.to_owned());
            } else {
                *unshowable = true;
            }
        }
        _ => {}
    }
}

struct Draft {
    text: Window,
    reasoning: Window,
    /// Calls of this model call by their position, at most [`MAX_PREPARING_TOOLS`].
    tools: BTreeMap<u32, ToolDraft>,
    /// False once the response is accepted: nothing further is collected for it.
    accepting: bool,
    reasoning_sealed: bool,
    /// A commit took the part's preview over, so it is not shown again until a
    /// fragment newer than that commit arrives.
    text_held: bool,
    reasoning_held: bool,
    pending: bool,
    /// What a client shows now, as far as this process knows.
    shown: Option<ComposingPreview>,
}

impl Draft {
    fn new(cuts: Cuts) -> Self {
        Self {
            text: Window::new(MAX_INLINE_MESSAGE_BYTES),
            reasoning: Window::new(MAX_INLINE_MESSAGE_BYTES),
            tools: BTreeMap::new(),
            accepting: true,
            reasoning_sealed: false,
            text_held: cuts.text.is_some(),
            reasoning_held: cuts.reasoning.is_some(),
            pending: false,
            shown: None,
        }
    }

    fn has_payload(&self) -> bool {
        !self.text.is_empty()
            || !self.reasoning.is_empty()
            || !self.tools.is_empty()
            || self.shown.is_some()
    }

    /// Everything that is to be shown now, from the retained windows.
    fn candidate(&self) -> Option<ComposingPreview> {
        let text = (!self.text_held && !self.text.is_empty()).then(|| self.text.shown().to_owned());
        let reasoning = (!self.reasoning_held && !self.reasoning.is_empty()).then(|| {
            let shown = self.reasoning.shown();
            ReasoningPreview {
                truncated: self.reasoning.total > shown.len() as u64,
                text: shown.to_owned(),
            }
        });
        let mut ids = std::collections::BTreeSet::new();
        let tools = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.previewable())
            // One call id names one call: a repeat could not be taken over on its own.
            .filter(|(_, tool)| {
                tool.call_id
                    .as_ref()
                    .is_none_or(|id| ids.insert(id.as_str()))
            })
            .map(|(index, tool)| PreparingTool {
                index: *index,
                call_id: tool.call_id.clone(),
                name: tool.name.clone().unwrap_or_default(),
                received_bytes: ReceivedBytes(tool.arguments.total),
                arguments_tail: tool.arguments.shown().to_owned(),
            })
            .collect();
        let preview = ComposingPreview {
            text,
            reasoning,
            tools,
        };
        (!preview.is_empty()).then_some(preview)
    }

    fn tool_call(
        &mut self,
        index: usize,
        call_id: Option<&str>,
        name: Option<&str>,
        arguments: &str,
    ) {
        let Ok(index) = u32::try_from(index) else {
            return;
        };
        if !self.tools.contains_key(&index) && self.tools.len() >= MAX_PREPARING_TOOLS {
            return;
        }
        let tool = self.tools.entry(index).or_insert_with(ToolDraft::new);
        if tool.retired {
            return;
        }
        assign(&mut tool.call_id, &mut tool.unshowable, call_id);
        assign(&mut tool.name, &mut tool.unshowable, name);
        tool.arguments.append(arguments);
        self.pending |= tool.previewable();
    }
}

impl Composing {
    pub(super) fn invalidate(&mut self, at: Duration) {
        *self = Self {
            invalidated_at: Some(at),
            ..Self::default()
        };
    }

    /// The reply was committed. It may be the previous model call's, so this call's
    /// retained text is not shown again without a text fragment newer than the commit.
    pub(super) fn retire_text(&mut self, run: &str, at: Duration) {
        self.cuts.entry(run.to_owned()).or_default().text = Some(at);
        self.retire(run, |draft| {
            draft.text_held = true;
            ComposingPreview::retire_text(&mut draft.shown);
        });
    }

    /// The reasoning was committed; the same applies to it as to the reply.
    pub(super) fn retire_reasoning(&mut self, run: &str, at: Duration) {
        self.cuts.entry(run.to_owned()).or_default().reasoning = Some(at);
        self.retire(run, |draft| {
            draft.reasoning_held = true;
            ComposingPreview::retire_reasoning(&mut draft.shown);
        });
    }

    /// A call started executing or was committed. Only the call with this id goes: a
    /// late commit of an earlier call must not close this model call's other previews.
    pub(super) fn retire_tool(&mut self, run: &str, call_id: &str) {
        self.retire(run, |draft| {
            for tool in draft.tools.values_mut() {
                if tool.call_id.as_deref() == Some(call_id) {
                    tool.retired = true;
                }
            }
            ComposingPreview::retire_tool(&mut draft.shown, call_id);
        });
    }

    fn retire(&mut self, run: &str, retire: impl FnOnce(&mut Draft)) {
        let Some(draft) = self.open.get_mut(run) else {
            return;
        };
        retire(draft);
        if !draft.accepting && draft.shown.is_none() {
            self.open.remove(run);
        }
    }

    /// Returns what this boundary needs published at once.
    fn observe(&mut self, run: &str, change: Change<'_>, at: Duration) -> Immediate {
        if self.invalidated_at.is_some_and(|cut| at <= cut) {
            return Immediate::Nothing;
        }
        match change {
            Change::Open => {
                let draft = Draft::new(self.cuts.get(run).copied().unwrap_or_default());
                clears(self.open.insert(run.to_owned(), draft))
            }
            Change::Close => clears(self.open.remove(run)),
            Change::ReasoningDone => {
                if let Some(draft) = self.open.get_mut(run).filter(|draft| draft.accepting) {
                    draft.reasoning_sealed = true;
                }
                Immediate::Nothing
            }
            Change::ResponseDone => self.finish_response(run),
            fragment => {
                self.fragment(run, fragment, at);
                Immediate::Nothing
            }
        }
    }

    /// The response is accepted. Its text goes now. What is displayed and has a
    /// successor stays until that successor takes over: a sealed reasoning waits for
    /// its committed row, a call with an id for its card. Everything else is dropped.
    fn finish_response(&mut self, run: &str) -> Immediate {
        let Some(draft) = self.open.get_mut(run) else {
            return Immediate::Nothing;
        };
        let before = draft.shown.take();
        let mut kept = before.clone();
        if let Some(preview) = &mut kept {
            preview.text = None;
            if !draft.reasoning_sealed {
                preview.reasoning = None;
            }
            preview.tools.retain(|tool| tool.call_id.is_some());
            if preview.is_empty() {
                kept = None;
            }
        }
        let outcome = match (&before, &kept) {
            (Some(before), Some(kept)) if before == kept => Immediate::Nothing,
            (Some(_), Some(kept)) => Immediate::Replace(kept.clone()),
            (Some(_), None) => Immediate::Clear,
            (None, _) => Immediate::Nothing,
        };
        if kept.is_none() {
            self.open.remove(run);
        } else {
            *draft = Draft {
                accepting: false,
                reasoning_sealed: draft.reasoning_sealed,
                shown: kept,
                ..Draft::new(Cuts::default())
            };
        }
        outcome
    }

    fn fragment(&mut self, run: &str, change: Change<'_>, at: Duration) {
        let meaningful = match &change {
            Change::Text(delta) | Change::Reasoning(delta) => !delta.is_empty(),
            Change::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => call_id.is_some() || name.is_some() || !arguments.is_empty(),
            _ => false,
        };
        if !meaningful || !self.open.get(run).is_some_and(|draft| draft.accepting) {
            return;
        }
        let admitted = self.open[run].has_payload()
            || self
                .open
                .iter()
                .filter(|(other, draft)| other.as_str() != run && draft.has_payload())
                .count()
                < MAX_BODY_RUNS;
        if !admitted {
            // Not even a later delta after another run closes can reopen this call.
            self.open.remove(run);
            return;
        }
        let cuts = self.cuts.get(run).copied().unwrap_or_default();
        let draft = self.open.get_mut(run).unwrap();
        match change {
            Change::Text(delta) => {
                draft.text.append(delta);
                if cuts.text.is_none_or(|cut| at > cut) {
                    draft.text_held = false;
                    draft.pending = true;
                }
            }
            Change::Reasoning(delta) if !draft.reasoning_sealed => {
                draft.reasoning.append(delta);
                if cuts.reasoning.is_none_or(|cut| at > cut) {
                    draft.reasoning_held = false;
                    draft.pending = true;
                }
            }
            Change::ToolCall {
                index,
                call_id,
                name,
                arguments,
            } => draft.tool_call(index, call_id, name, arguments),
            _ => {}
        }
    }
}

fn clears(draft: Option<Draft>) -> Immediate {
    match draft {
        Some(Draft { shown: Some(_), .. }) => Immediate::Clear,
        _ => Immediate::Nothing,
    }
}

impl Projection {
    pub(super) fn observe_composing(&self, event: &event_bus::Event) {
        let Some((run, change)) = classify(&event.kind) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        let immediate = state.composing.observe(run, change, event.meta.monotonic);
        let preview = match immediate {
            Immediate::Nothing => return,
            Immediate::Clear => None,
            Immediate::Replace(preview) => Some(preview),
        };
        if let Some(summary) = state.models.runs.get(run) {
            let update = ConversationEvent::ComposingChanged {
                thread: summary.thread.clone(),
                run: summary.id.clone(),
                preview,
            };
            state.publish_composing(update, self.limits);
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
            if !draft.accepting || !draft.pending || composing.last_sent.contains_key(run) {
                continue;
            }
            let Some(summary) = models.runs.get(run) else {
                continue;
            };
            draft.pending = false;
            let preview = draft.candidate();
            if preview == draft.shown {
                continue;
            }
            let event = ConversationEvent::ComposingChanged {
                thread: summary.thread.clone(),
                run: summary.id.clone(),
                preview: preview.clone(),
            };
            if event.validate().is_ok() {
                draft.shown = preview;
                composing.last_sent.insert(run.clone(), now);
                events.push(event);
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

    const SECOND: Duration = Duration::from_secs(1);

    fn at(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    fn open(state: &mut Composing, run: &str) {
        state.observe(run, Change::Open, Duration::ZERO);
    }

    fn append(state: &mut Composing, run: &str, text: &str) {
        state.observe(run, Change::Text(text), SECOND);
    }

    fn think(state: &mut Composing, run: &str, text: &str) {
        state.observe(run, Change::Reasoning(text), SECOND);
    }

    fn call(
        state: &mut Composing,
        run: &str,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: &str,
    ) {
        state.observe(
            run,
            Change::ToolCall {
                index,
                call_id: id,
                name,
                arguments,
            },
            SECOND,
        );
    }

    /// What a flush would publish, recorded as shown.
    fn show(state: &mut Composing, run: &str) -> Option<ComposingPreview> {
        let draft = state.open.get_mut(run).unwrap();
        draft.pending = false;
        draft.shown = draft.candidate();
        draft.shown.clone()
    }

    fn shown(state: &Composing, run: &str) -> Option<ComposingPreview> {
        state.open.get(run).and_then(|draft| draft.shown.clone())
    }

    #[test]
    fn only_nonempty_fragments_take_a_slot_and_denied_calls_do_not_reopen() {
        let mut state = Composing::default();
        for id in ["a", "b", "c", "d", "e", "f"] {
            open(&mut state, id);
        }
        append(&mut state, "a", "");
        think(&mut state, "a", "");
        append(&mut state, "unknown", "no boundary");
        append(&mut state, "e", "first visible");
        assert_eq!(state.open["e"].text.shown(), "first visible");
        append(&mut state, "a", "a");
        think(&mut state, "b", "b");
        call(&mut state, "c", 0, Some("call"), Some("shell"), "");
        // The fourth run with a payload takes the last slot; the fifth finds none.
        append(&mut state, "f", "no slot");
        for id in ["a", "b", "c", "e"] {
            assert!(state.open[id].has_payload(), "{id}");
        }
        state.observe("a", Change::Close, at(2));
        append(&mut state, "f", "still ignored");
        assert!(!state.open.contains_key("f"));
        assert!(!state.open.contains_key("unknown"));
        open(&mut state, "f");
        append(&mut state, "f", "next call");
        assert_eq!(state.open["f"].text.shown(), "next call");
    }

    #[test]
    fn keeps_a_bounded_utf8_safe_recent_window_of_the_response() {
        let mut draft = Draft::new(Cuts::default());
        for _ in 0..(8 * MAX_INLINE_MESSAGE_BYTES / 3) {
            assert!(draft.text.append("é🙂"));
            assert!(draft.text.text.len() <= 2 * MAX_INLINE_MESSAGE_BYTES);
            assert_eq!(draft.text.text.capacity(), 2 * MAX_INLINE_MESSAGE_BYTES);
        }
        assert!(draft.text.append("tail"));
        let preview = draft.candidate().unwrap();
        let text = preview.text.clone().unwrap();
        assert!(text.len() <= MAX_INLINE_MESSAGE_BYTES);
        assert!(text.len() > MAX_INLINE_MESSAGE_BYTES - 4);
        assert!(text.ends_with("🙂tail"));
        draft.shown = Some(preview);
        assert!(!draft.text.append(""));
        assert_eq!(
            draft.candidate(),
            draft.shown,
            "an unchanged window is not republished"
        );
    }

    #[test]
    fn a_huge_delta_shows_the_exact_tail_of_the_whole_response_at_fixed_capacity() {
        let limit = MAX_INLINE_MESSAGE_BYTES;
        let expected = |full: &str| full[full.ceil_char_boundary(full.len() - limit)..].to_owned();
        // Each earlier prefix and tail shifts which byte of a 2-, 3- or 4-byte
        // character the cut lands on.
        for earlier in ["", "b", "be", "bef", "before ", "ééé", "🙂🙂🙂"] {
            for (unit, end) in [("é", "end🙂"), ("🙂", "end"), ("€", "é"), ("a", "🙂")] {
                let huge = format!("{}{end}", unit.repeat(8 * 1024 * 1024 / unit.len()));
                let mut window = Window::new(limit);
                assert!(window.append(earlier) || earlier.is_empty());
                assert!(window.append(&huge));
                assert_eq!(window.text.capacity(), 2 * limit);
                let full = format!("{earlier}{huge}");
                assert_eq!(
                    window.shown(),
                    expected(&full),
                    "{earlier:?} {unit:?} {end:?}"
                );
                assert_eq!(window.total, full.len() as u64);

                assert!(window.append(" more"));
                assert_eq!(window.text.capacity(), 2 * limit);
                let full = format!("{full} more");
                assert_eq!(window.shown(), expected(&full));
            }
        }
    }

    #[test]
    fn reasoning_keeps_the_end_and_says_when_the_beginning_is_gone() {
        let mut state = Composing::default();
        open(&mut state, "r");
        think(&mut state, "r", "short");
        let preview = show(&mut state, "r").unwrap();
        let reasoning = preview.reasoning.unwrap();
        assert_eq!(
            (reasoning.text.as_str(), reasoning.truncated),
            ("short", false)
        );
        assert!(preview.text.is_none() && preview.tools.is_empty());

        think(&mut state, "r", &"x".repeat(MAX_INLINE_MESSAGE_BYTES));
        think(&mut state, "r", "end🙂");
        let reasoning = show(&mut state, "r").unwrap().reasoning.unwrap();
        assert!(reasoning.truncated);
        assert!(reasoning.text.len() <= MAX_INLINE_MESSAGE_BYTES);
        assert!(reasoning.text.ends_with("xend🙂"));
        assert_eq!(
            state.open["r"].reasoning.text.capacity(),
            2 * MAX_INLINE_MESSAGE_BYTES
        );
    }

    #[test]
    fn a_tool_is_shown_from_its_name_with_the_bytes_and_the_end_of_its_arguments() {
        let mut state = Composing::default();
        open(&mut state, "r");
        // Arguments before a name are counted and kept, but nothing is shown yet.
        call(&mut state, "r", 3, None, None, "{\"a\":");
        assert!(state.open["r"].candidate().is_none());
        call(&mut state, "r", 3, Some("call-3"), Some("write_file"), "");
        let tool = show(&mut state, "r").unwrap().tools.remove(0);
        assert_eq!(
            (tool.index, tool.call_id.as_deref(), tool.name.as_str()),
            (3, Some("call-3"), "write_file")
        );
        assert_eq!(tool.received_bytes.get(), 5);
        assert_eq!(tool.arguments_tail, "{\"a\":");

        // Later fragments carry no name or id; they do not erase them, and a changed
        // byte count is shown even when the displayed tail would be the same.
        call(
            &mut state,
            "r",
            3,
            None,
            None,
            &"é".repeat(MAX_ARGUMENTS_TAIL_BYTES),
        );
        let first = show(&mut state, "r").unwrap().tools.remove(0);
        assert_eq!(first.name, "write_file");
        assert_eq!(first.call_id.as_deref(), Some("call-3"));
        assert_eq!(
            first.received_bytes.get(),
            5 + 2 * MAX_ARGUMENTS_TAIL_BYTES as u64
        );
        assert_eq!(
            first.arguments_tail,
            "é".repeat(MAX_ARGUMENTS_TAIL_BYTES / 2)
        );
        call(&mut state, "r", 3, None, None, "é");
        let second = show(&mut state, "r").unwrap().tools.remove(0);
        assert_eq!(second.arguments_tail, first.arguments_tail);
        assert_eq!(second.received_bytes.get(), first.received_bytes.get() + 2);
    }

    #[test]
    fn a_name_of_only_whitespace_names_nothing_and_a_later_real_one_is_taken_as_written() {
        let mut state = Composing::default();
        open(&mut state, "r");
        call(&mut state, "r", 0, Some(" \t"), Some(" \t\n"), "{\"a\":");
        assert!(state.open["r"].candidate().is_none(), "nothing to name yet");
        assert!(!state.open["r"].pending);
        call(
            &mut state,
            "r",
            0,
            Some("call-0"),
            Some(" write file "),
            "1}",
        );
        let tool = show(&mut state, "r").unwrap().tools.remove(0);
        assert_eq!(tool.name, " write file ", "a real name is kept as written");
        assert_eq!(tool.call_id.as_deref(), Some("call-0"));
        assert_eq!(
            tool.received_bytes.get(),
            7,
            "bytes counted before the name was known"
        );
        assert_eq!(tool.arguments_tail, "{\"a\":1}");
    }

    #[test]
    fn calls_sharing_an_id_show_only_the_first() {
        let mut state = Composing::default();
        open(&mut state, "r");
        call(&mut state, "r", 0, Some("same"), Some("shell"), "");
        call(&mut state, "r", 1, Some("same"), Some("shell"), "");
        call(&mut state, "r", 2, Some("other"), Some("shell"), "");
        let tools = show(&mut state, "r").unwrap().tools;
        let seen: Vec<_> = tools
            .iter()
            .map(|t| (t.index, t.call_id.clone().unwrap()))
            .collect();
        assert_eq!(seen, [(0, "same".into()), (2, "other".into())]);
        state.retire_tool("r", "same");
        assert_eq!(
            shown(&state, "r")
                .unwrap()
                .tools
                .iter()
                .map(|t| t.index)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(
            state.open["r"].candidate(),
            shown(&state, "r"),
            "the repeat does not come back"
        );
    }

    #[test]
    fn parallel_calls_stay_apart_by_index_and_are_bounded() {
        let mut state = Composing::default();
        open(&mut state, "r");
        for index in [7, 2, 5, 0] {
            call(
                &mut state,
                "r",
                index,
                Some(&format!("c{index}")),
                Some("shell"),
                "x",
            );
        }
        // A fifth call, a position that does not fit a u32 and an unusable one are not shown.
        call(&mut state, "r", 9, Some("c9"), Some("shell"), "x");
        call(
            &mut state,
            "r",
            usize::MAX,
            Some("huge"),
            Some("shell"),
            "x",
        );
        let tools = show(&mut state, "r").unwrap().tools;
        let seen: Vec<_> = tools
            .iter()
            .map(|t| (t.index, t.call_id.clone().unwrap()))
            .collect();
        assert_eq!(
            seen,
            [
                (0, "c0".into()),
                (2, "c2".into()),
                (5, "c5".into()),
                (7, "c7".into())
            ]
        );
        assert!(tools.iter().all(|t| t.name == "shell"));
        assert_eq!(state.open["r"].tools.len(), MAX_PREPARING_TOOLS);
        assert!(
            state.open["r"]
                .tools
                .values()
                .all(|t| t.arguments.text.capacity() <= 2 * MAX_ARGUMENTS_TAIL_BYTES)
        );

        // A name or id that cannot be shown whole removes that call only.
        let mut state = Composing::default();
        open(&mut state, "r");
        append(&mut state, "r", "body stays");
        call(
            &mut state,
            "r",
            0,
            Some("ok"),
            Some(&"n".repeat(MAX_NAME_BYTES + 1)),
            "x",
        );
        call(
            &mut state,
            "r",
            1,
            Some(&"i".repeat(MAX_NAME_BYTES + 1)),
            Some("shell"),
            "x",
        );
        call(
            &mut state,
            "r",
            2,
            Some(&"i".repeat(MAX_NAME_BYTES)),
            Some(&"n".repeat(MAX_NAME_BYTES)),
            "x",
        );
        let preview = show(&mut state, "r").unwrap();
        assert_eq!(preview.text.as_deref(), Some("body stays"));
        assert_eq!(preview.tools.len(), 1);
        assert_eq!(preview.tools[0].index, 2);
        preview.validate().unwrap();
    }

    #[test]
    fn a_response_end_keeps_only_what_has_a_successor_that_will_take_over() {
        let build = |sealed: bool| {
            let mut state = Composing::default();
            open(&mut state, "r");
            append(&mut state, "r", "answer");
            think(&mut state, "r", "thinking");
            call(&mut state, "r", 0, Some("known"), Some("shell"), "{}");
            call(&mut state, "r", 1, None, Some("anonymous"), "{}");
            show(&mut state, "r").unwrap();
            // A call whose name arrives after the last flush was never displayed.
            call(&mut state, "r", 2, Some("late"), Some("shell"), "{}");
            if sealed {
                state.observe("r", Change::ReasoningDone, SECOND);
            }
            state
        };

        let mut state = build(true);
        let Immediate::Replace(kept) = state.observe("r", Change::ResponseDone, SECOND) else {
            panic!("a preview with a successor remains");
        };
        assert!(kept.text.is_none());
        assert_eq!(kept.reasoning.as_ref().unwrap().text, "thinking");
        assert_eq!(kept.tools.len(), 1);
        assert_eq!(kept.tools[0].call_id.as_deref(), Some("known"));
        assert_eq!(shown(&state, "r"), Some(kept));
        assert!(!state.open["r"].accepting);
        // Nothing more is collected for the frozen response, and nothing is republished.
        append(&mut state, "r", "straggler");
        call(&mut state, "r", 0, None, None, "more");
        think(&mut state, "r", "more");
        assert!(state.open["r"].text.is_empty());
        assert!(!state.open["r"].pending);

        // Reasoning that never completed has no committed row to hand over to.
        let mut state = build(false);
        let Immediate::Replace(kept) = state.observe("r", Change::ResponseDone, SECOND) else {
            panic!("the call with an id remains");
        };
        assert!(kept.reasoning.is_none() && kept.text.is_none() && kept.tools.len() == 1);

        // A preview that held only text is cleared and its draft gone.
        let mut state = Composing::default();
        open(&mut state, "r");
        append(&mut state, "r", "answer");
        show(&mut state, "r").unwrap();
        assert_eq!(
            state.observe("r", Change::ResponseDone, SECOND),
            Immediate::Clear
        );
        assert!(state.open.is_empty());
        // Never displayed: nothing to publish.
        open(&mut state, "r");
        append(&mut state, "r", "answer");
        assert_eq!(
            state.observe("r", Change::ResponseDone, SECOND),
            Immediate::Nothing
        );
        assert!(state.open.is_empty());
    }

    #[test]
    fn each_successor_removes_only_its_own_part_and_the_last_one_removes_the_preview() {
        let build = || {
            let mut state = Composing::default();
            open(&mut state, "r");
            append(&mut state, "r", "answer");
            think(&mut state, "r", "thinking");
            call(&mut state, "r", 0, Some("a"), Some("shell"), "{}");
            call(&mut state, "r", 1, Some("b"), Some("shell"), "{}");
            show(&mut state, "r").unwrap();
            state
        };
        let mut state = build();
        state.retire_text("r", at(5));
        let preview = shown(&state, "r").unwrap();
        assert!(preview.text.is_none() && preview.reasoning.is_some() && preview.tools.len() == 2);
        assert_eq!(
            state.open["r"].candidate(),
            Some(preview),
            "retained text is not shown again"
        );

        let mut state = build();
        state.retire_reasoning("r", at(5));
        let preview = shown(&state, "r").unwrap();
        assert!(preview.text.is_some() && preview.reasoning.is_none() && preview.tools.len() == 2);

        let mut state = build();
        state.retire_tool("r", "a");
        state.retire_tool("r", "unrelated");
        state.retire_tool("other-run", "b");
        let preview = shown(&state, "r").unwrap();
        assert!(preview.text.is_some() && preview.reasoning.is_some());
        assert_eq!(preview.tools.len(), 1);
        assert_eq!(preview.tools[0].call_id.as_deref(), Some("b"));
        // A retired call is not shown again by its own later fragments or a new flush.
        call(&mut state, "r", 0, None, None, "more");
        assert_eq!(state.open["r"].candidate(), Some(preview));

        // Frozen at the response end, the preview leaves with its last successor.
        let mut state = build();
        state.observe("r", Change::ReasoningDone, SECOND);
        state.observe("r", Change::ResponseDone, SECOND);
        state.retire_text("r", at(5));
        state.retire_tool("r", "a");
        state.retire_reasoning("r", at(5));
        assert!(state.open.contains_key("r"));
        state.retire_tool("r", "b");
        assert!(
            !state.open.contains_key("r"),
            "no preview and nothing to collect"
        );
    }

    #[test]
    fn a_displayed_preview_is_republished_only_on_a_part_fragment_after_its_commit() {
        for reasoning in [false, true] {
            let mut state = Composing::default();
            open(&mut state, "r");
            let feed = |state: &mut Composing, text: &str| {
                if reasoning {
                    think(state, "r", text)
                } else {
                    append(state, "r", text)
                }
            };
            feed(&mut state, "first");
            call(&mut state, "r", 0, Some("a"), Some("shell"), "");
            show(&mut state, "r").unwrap();
            if reasoning {
                state.retire_reasoning("r", at(3));
            } else {
                state.retire_text("r", at(3));
            }
            let part = |state: &Composing| {
                let preview = state.open["r"].candidate().unwrap();
                if reasoning {
                    preview.reasoning.map(|r| r.text)
                } else {
                    preview.text
                }
            };
            assert_eq!(part(&state), None);
            assert_eq!(state.open["r"].tools.len(), 1);
            assert_eq!(
                shown(&state, "r").unwrap().tools.len(),
                1,
                "other parts stay shown"
            );
            state.observe(
                "r",
                if reasoning {
                    Change::Reasoning("older")
                } else {
                    Change::Text("older")
                },
                at(2),
            );
            assert_eq!(
                part(&state),
                None,
                "a fragment at or before the cutoff stays held"
            );
            state.observe(
                "r",
                if reasoning {
                    Change::Reasoning(" newer")
                } else {
                    Change::Text(" newer")
                },
                at(4),
            );
            assert!(state.open["r"].pending);
            assert_eq!(part(&state).as_deref(), Some("firstolder newer"));
        }
    }

    #[test]
    fn only_correlated_fragments_opened_since_invalidation_are_eligible() {
        let mut state = Composing::default();
        open(&mut state, "r");
        append(&mut state, "r", "was live");
        state.invalidate(at(2));
        state.observe("r", Change::Open, at(1));
        state.observe("r", Change::Text("missing open"), at(3));
        assert!(state.open.is_empty());
        state.observe("r", Change::Open, at(3));
        for event in [
            MessageEvent::MessageDelta {
                run_id: None,
                delta: "unattributed".into(),
            },
            MessageEvent::ReasoningDelta {
                run_id: None,
                delta: "unattributed reasoning".into(),
            },
            MessageEvent::ToolCallDelta {
                run_id: None,
                index: 0,
                call_id: None,
                tool_name: None,
                arguments_delta: "unattributed".into(),
            },
        ] {
            assert!(classify(&event.into()).is_none());
        }
        state.observe("r", Change::Text("new"), at(4));
        assert_eq!(state.open["r"].text.shown(), "new");
    }

    #[test]
    fn all_terminal_boundaries_drop_every_pending_part_and_only_clear_if_shown() {
        let run_id = || "r".to_owned();
        let mut endings: Vec<EventKind> = vec![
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
                cursor_transport: None,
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
                detail: None,
            }
            .into(),
            model_boundary_kind(),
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
            for displayed in [false, true] {
                let mut state = Composing::default();
                open(&mut state, "r");
                append(&mut state, "r", "pending");
                think(&mut state, "r", "pending");
                call(&mut state, "r", 0, Some("a"), Some("shell"), "{");
                if displayed {
                    show(&mut state, "r").unwrap();
                }
                let (run, change) = classify(ending).unwrap();
                let reopened = matches!(change, Change::Open);
                let expected = if displayed {
                    Immediate::Clear
                } else {
                    Immediate::Nothing
                };
                assert_eq!(state.observe(run, change, at(2)), expected, "{ending:?}");
                if reopened {
                    // The new model call starts empty and nothing of the old one returns.
                    assert!(!state.open["r"].has_payload(), "{ending:?}");
                } else {
                    append(&mut state, "r", "ignored retry remainder");
                    call(&mut state, "r", 0, None, None, "ignored");
                    assert!(state.open.is_empty(), "{ending:?}");
                }
            }
        }
    }

    fn model_boundary_kind() -> EventKind {
        BusLifecycle::RunProgress {
            run_id: "r".into(),
            activity: RunActivity::Model,
            compaction_operation_id: None,
            context: None,
        }
        .into()
    }
}
