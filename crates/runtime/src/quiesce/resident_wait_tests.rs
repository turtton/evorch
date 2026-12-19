//! A main call that waits for a resident SDK place leaves the wait for a safe point when a quiesce
//! wants an acknowledgement, through the real agent loop and the restart coordinator. The model
//! is the scripted `GateModel`; the wait is its `ScriptStep::Wait`, which ends when the call's
//! yield fires.
//!
//! Nothing sleeps: the stub signals when it is waiting, and the coordinator acknowledges through
//! `wait_quiesced`.
use super::fixture::{Fixture, ScriptStep};
use crate::{AgentModel, Role, RoutePinRecord};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

// Given: a fresh run (nothing sent, no stored input) whose first call was asked to switch before
//        it sent anything, and whose second call waits for a resident place
// When: a restart quiesce is requested
// Then: the call leaves the wait, the run acknowledges, and the stored intent says nothing was
//       sent: an active checkpoint with no provider input. Without the flag restored by the
//       unsent switch, the safe point would refuse the run ("model did not expose its input")
#[tokio::test]
async fn a_run_that_waited_after_an_unsent_switch_is_sealed_with_no_input() {
    let f = Fixture::new(0);
    {
        let mut script = f.model.script.lock().unwrap();
        script.push_back(ScriptStep::SwitchUnsent);
        script.push_back(ScriptStep::Wait);
    }
    let run = f.start();
    f.model.script_entered.notified().await;

    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime
        .wait_quiesced()
        .await
        .expect("the waiting run acknowledges");
    let intent = f.intent(run);
    assert!(intent.active);
    assert!(intent.checkpoint.is_some());
    assert_eq!(intent.provider_input, None);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0, "nothing was sent");

    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    f.cleanup(run).await;
}

// Given: a run whose first call sent its request, stored its input X, and was asked to switch,
//        and whose second call waits for a resident place
// When: a restart quiesce is requested
// Then: the run acknowledges, and the stored intent keeps X: a send is never taken back
#[tokio::test]
async fn a_run_that_waited_after_a_sent_switch_keeps_its_stored_input() {
    let f = Fixture::new(0);
    {
        let mut script = f.model.script.lock().unwrap();
        script.push_back(ScriptStep::SwitchSent);
        script.push_back(ScriptStep::Wait);
    }
    let run = f.start();
    f.model.script_entered.notified().await;
    let sent = f.model.input.lock().unwrap().clone();
    assert!(sent.is_some());

    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime.wait_quiesced().await.expect("acknowledged");
    let intent = f.intent(run);
    assert_eq!(intent.provider_input, sent);
    assert!(
        !intent.provider_input.unwrap().request.messages.is_empty(),
        "the messages are kept"
    );

    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    f.cleanup(run).await;
}

/// The model a reload installs: it keeps the pins it is given and never answers.
#[derive(Default)]
struct Reloaded {
    pins: Mutex<Vec<RoutePinRecord>>,
    /// Signalled when the run asks the reloaded model for its next answer.
    asked: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl AgentModel for Reloaded {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "reloaded".into()
    }

    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        self.asked.notify_one();
        std::future::pending().await
    }

    fn restore_route_pins(&self, _: &str, pins: &[RoutePinRecord]) {
        self.pins.lock().unwrap().extend(pins.iter().cloned());
    }
}

// Given: a run whose call writes a route pin to the generation that serves it, and a reload that
//        replaces the live model while the call is in flight
// When: the call ends with an answer, and, in another run, when it is cancelled
// Then: either way the live generation holds the pin the call wrote
#[tokio::test]
async fn the_pins_a_call_wrote_reach_the_live_model_whatever_the_call_ends_in() {
    for cancel in [false, true] {
        let f = Fixture::with_live_model(0);
        f.model.script.lock().unwrap().push_back(ScriptStep::Pin);
        let run = f.start();
        f.model.entered.notified().await;
        let reloaded = Arc::new(Reloaded::default());
        f.live.as_ref().unwrap().replace(reloaded.clone());
        assert!(
            reloaded.pins.lock().unwrap().is_empty(),
            "nothing to copy yet"
        );

        if cancel {
            f.runtime.cancel(run).unwrap();
            let _ = f.runtime.wait(run).await;
        } else {
            f.model.release.add_permits(1);
            reloaded.asked.notified().await;
        }
        let carried = reloaded.pins.lock().unwrap().clone();
        assert_eq!(
            carried,
            f.model.pins.lock().unwrap().clone(),
            "cancel={cancel}"
        );
        assert!(!carried.is_empty());
        if !cancel {
            f.cleanup(run).await;
        }
    }
}
