//! Which runs the quota hold at the top of the loop applies to, and how it ends. The model is a
//! stub that reports the stop of profile `p` for every run; the loop state is the bare fixture.
use super::*;
use crate::ProviderCapacity;
use futures_util::poll;
use providers::{ContentBlock, Message, Role as MessageRole};
use std::task::Poll;

struct QuotaModel(ProviderCapacity);

#[async_trait::async_trait]
impl AgentModel for QuotaModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        unreachable!("these tests never send")
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn initial_quota_hold(&self, _: &AgentInvocationContext, _: Role) -> Option<crate::QuotaHold> {
        self.0.quota_hold("p")
    }
}

fn capacity(stopped: bool) -> ProviderCapacity {
    let mut config = config::Config::default();
    config.providers.insert(
        "p".into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    let capacity = ProviderCapacity::from_config(&config);
    set_stop(&capacity, stopped);
    capacity
}

fn set_stop(capacity: &ProviderCapacity, stopped: bool) {
    let (version, _) = capacity.applied_stop_profiles();
    let stops = stopped
        .then(|| ("p".to_owned(), "quota 92%".to_owned()))
        .into_iter()
        .collect();
    assert!(capacity.replace_quota_stops(version, stops));
}

fn new_state(
    capacity: &ProviderCapacity,
) -> (watch::Sender<RunInterrupt>, crate::AgentRuntime, LoopState) {
    let (cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = super::delegate_cleanup_tests::fixture(cancel_rx);
    state.shared.model = Arc::new(QuotaModel(capacity.clone()));
    (cancel, runtime, state)
}

fn assistant(text: &str) -> Message {
    Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

// Given: contexts as a restart keeps them
// Then: only a context with no response, no compaction and no recorded provider input is unsent,
//       so the answer is the same before and after a restart
#[tokio::test]
async fn only_a_run_with_nothing_sent_or_inherited_is_unsent() {
    let capacity = capacity(true);
    let (_cancel, _runtime, mut state) = new_state(&capacity);
    state.context.push_user("question");
    assert!(state.first_request_unsent());

    // A run forked from another conversation starts from its earlier answers.
    state
        .context
        .push_assistant(assistant("an inherited answer"));
    state.context.push_user("the fork's own question");
    assert!(!state.first_request_unsent());

    let (_cancel, _runtime, mut state) = new_state(&capacity);
    state.context.push_user("question");
    state.provider_request_started = true;
    assert!(!state.first_request_unsent());
}

// Given: a stopped profile
// Then: a run that is not unsent passes the hold at once and is never registered as held
#[tokio::test]
async fn a_run_that_is_not_unsent_is_never_held() {
    let capacity = capacity(true);
    let (_cancel, _runtime, mut state) = new_state(&capacity);
    state.context.push_user("question");
    state
        .context
        .push_assistant(assistant("an inherited answer"));
    state.context.push_user("the fork's own question");
    let mut hold = Box::pin(state.hold_first_request_for_quota());
    assert_eq!(poll!(&mut hold), Poll::Ready(true));
    drop(hold);
    assert!(capacity.quota_waiting().is_empty());
}

// Given: an unsent run held back by a stopped profile
// Then: it is registered while it waits; the stop lifting lets it through and ends the wait; a
//       Stop ends it with the run stopped, and nothing stays registered either way
#[tokio::test]
async fn an_unsent_run_is_held_until_the_stop_lifts_or_it_is_stopped() {
    let capacity = capacity(true);
    let (_cancel, _runtime, mut state) = new_state(&capacity);
    state.context.push_user("question");
    let id = state.task.run_id.to_string();
    {
        let mut hold = Box::pin(state.hold_first_request_for_quota());
        assert_eq!(poll!(&mut hold), Poll::Pending);
        assert!(capacity.is_quota_waiting(&id));
        set_stop(&capacity, false);
        assert!(hold.await);
    }
    assert!(!capacity.is_quota_waiting(&id));

    set_stop(&capacity, true);
    let (cancel, _runtime, mut state) = new_state(&capacity);
    state.context.push_user("question");
    state.transition(AgentRunPhase::Running, None).unwrap();
    let id = state.task.run_id.to_string();
    {
        let mut hold = Box::pin(state.hold_first_request_for_quota());
        assert_eq!(poll!(&mut hold), Poll::Pending);
        assert!(capacity.is_quota_waiting(&id));
        cancel.send(RunInterrupt::Stop).unwrap();
        assert!(!hold.await);
    }
    assert!(!capacity.is_quota_waiting(&id));
    assert_eq!(state.run_state.phase(), AgentRunPhase::Stopped);
}
