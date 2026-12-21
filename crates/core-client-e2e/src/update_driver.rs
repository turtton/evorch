//! Exercise the real desktop actor with the same actions as the Update tab.
//! All waits use the window's change notification.
use gui::core_client::{
    Shared,
    connection::Action,
    update::{UpdateAction, View},
};
use std::sync::{Arc, Mutex};

pub struct Driver<'a> {
    pub runtime: &'a tokio::runtime::Runtime,
    pub shared: &'a Arc<Mutex<Shared>>,
    pub actions: &'a tokio::sync::mpsc::Sender<Action>,
}

impl Driver<'_> {
    pub fn until(&self, ready: impl Fn(&Shared) -> bool) {
        let shared = self.shared;
        self.runtime.block_on(async move {
            let changed = shared.lock().unwrap().changed.clone();
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if ready(&shared.lock().unwrap()) {
                    return;
                }
                notified.await;
            }
        });
    }

    fn send(&self, action: UpdateAction) {
        let actions = self.actions;
        self.runtime
            .block_on(async move { actions.send(Action::Update(action)).await.unwrap() });
    }

    /// Connect, build, review and start. Return the stop operation id.
    pub fn begin(&self, target: &str) -> String {
        self.until(|s| s.connected);
        self.send(UpdateAction::Targets);
        self.until(|s| s.update.targets.is_some() || s.update.unavailable);
        {
            let state = self.shared.lock().unwrap();
            let targets = state
                .update
                .targets
                .as_ref()
                .expect("the core offers Update");
            assert_eq!(
                targets.ids,
                [target],
                "the target saved after the core started"
            );
        }
        let serial = self.shared.lock().unwrap().update.serial;
        self.send(UpdateAction::Build {
            target: target.into(),
            serial,
        });
        self.until(|s| matches!(s.update.view, View::Prepared(_)) || s.update.error.is_some());
        assert!(
            matches!(self.shared.lock().unwrap().update.view, View::Prepared(_)),
            "build failed: {:?}",
            self.shared.lock().unwrap().update.error
        );
        // The tab shows the confirmation before the counts are read, as the click that asks for them does.
        {
            let mut state = self.shared.lock().unwrap();
            let View::Prepared(prepared) = state.update.view.clone() else {
                unreachable!()
            };
            state.update.view = View::Confirming {
                prepared,
                counts: None,
            };
        }
        self.send(UpdateAction::Confirm { serial });
        self.until(|s| {
            matches!(
                &s.update.view,
                View::Confirming {
                    counts: Some(_),
                    ..
                }
            )
        });
        let (projection, counts) = {
            let state = self.shared.lock().unwrap();
            let View::Confirming { counts, .. } = &state.update.view else {
                unreachable!()
            };
            (state.projection, counts.unwrap())
        };
        assert_eq!(
            counts.working, 0,
            "nothing is running: the conversation waits for the next message"
        );
        self.send(UpdateAction::Start {
            projection,
            serial,
            counts,
        });
        self.until(|s| s.update.stop_operation.is_some() || s.update.error.is_some());
        assert!(
            self.shared.lock().unwrap().update.error.is_none(),
            "stop failed: {:?}",
            self.shared.lock().unwrap().update.error
        );
        self.shared
            .lock()
            .unwrap()
            .update
            .stop_operation
            .clone()
            .unwrap()
    }

    pub fn succeeded(shared: &Shared) -> bool {
        matches!(&shared.update.view,
            View::Flow(flow) if flow.steps.iter().all(|s| matches!(s, gui::core_client::update::StepState::Done)))
    }
}
