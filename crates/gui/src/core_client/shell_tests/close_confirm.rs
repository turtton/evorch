//! The question asked when the window is closed.
use super::*;
use egui::{ViewportCommand, ViewportEvent, ViewportId};
use egui_kittest::kittest::NodeT;
use workbench_client::StopUpdate;
use workbench_protocol::namespaces::lifecycle::AdminId;
use workbench_protocol::namespaces::lifecycle::restart::{
    StopFact, StopTerminal, StopTerminalReason,
};

const HEADING: &str = "Close the evorch window?";

fn started(patch: impl FnOnce(&mut Shared)) -> Screen {
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            if !shared.capabilities.contains(&Capability::SafeRestart) {
                shared.capabilities.push(Capability::SafeRestart);
            }
            patch(shared);
        },
    );
    screen.settle();
    screen.harness.run_steps(4);
    screen
}

pub(super) fn close_requested(screen: &mut Screen) -> Vec<ViewportCommand> {
    screen
        .harness
        .input_mut()
        .viewports
        .entry(ViewportId::ROOT)
        .or_default()
        .events
        .push(ViewportEvent::Close);
    screen.harness.step();
    let first = commands(screen);
    // The question is laid out invisibly the first time, and takes input from the next frame.
    screen.harness.run_steps(2);
    first
}

/// Steps until the window is told to close, a few frames at most.
fn closes(screen: &mut Screen) -> bool {
    for _ in 0..4 {
        screen.harness.step();
        if commands(screen).contains(&ViewportCommand::Close) {
            return true;
        }
    }
    false
}

fn commands(screen: &Screen) -> Vec<ViewportCommand> {
    screen
        .harness
        .output()
        .viewport_output
        .get(&ViewportId::ROOT)
        .map(|output| output.commands.clone())
        .unwrap_or_default()
}

fn clean_stops(screen: &mut Screen) -> usize {
    let mut count = 0;
    while let Ok(action) = screen.actions.try_recv() {
        if matches!(action, Action::CleanStop { .. }) {
            count += 1;
        }
    }
    count
}

fn shown(screen: &Screen, label: &str) -> bool {
    screen.harness.query_by_label(label).is_some()
}

// Given: the connected window
// When: the window's close button is pressed
// Then: the close is cancelled and the question is asked, with the work the core has
#[test]
fn closing_the_window_asks_first() {
    let mut screen = started(|_| ());

    let first = close_requested(&mut screen);

    assert!(first.contains(&ViewportCommand::CancelClose));
    assert!(!first.contains(&ViewportCommand::Close));
    assert!(shown(&screen, HEADING));
    assert!(shown(&screen, "The core keeps running unless you stop it."));
    assert!(shown(&screen, "1 thread running"));
    assert!(shown(&screen, "1 waiting for you"));
    for button in ["Close window only", "Stop core and close", "Cancel"] {
        assert!(
            screen.harness.query_by_label_contains(button).is_some(),
            "{button}"
        );
    }
    screen.capture("close-1-ask");
}

// Given: the question asked
// When: "Close window only" is pressed
// Then: the window is closed, with no stop asked of the core
#[test]
fn close_window_only_leaves_the_core_alone() {
    let mut screen = started(|_| ());
    close_requested(&mut screen);
    screen
        .harness
        .get_by_label_contains("Close window only")
        .click();
    assert!(closes(&mut screen));
    assert_eq!(clean_stops(&mut screen), 0);

    assert!(
        !close_requested(&mut screen).contains(&ViewportCommand::CancelClose),
        "the close that follows is let through"
    );
}

// Given: the question asked
// When: Cancel is pressed, or Esc
// Then: the window stays, and the next close asks again
#[test]
fn cancel_and_escape_keep_the_window() {
    let mut screen = started(|_| ());
    close_requested(&mut screen);
    screen.harness.get_by_label("Cancel").click();
    screen.harness.run_steps(2);
    assert!(!shown(&screen, HEADING));
    assert!(!commands(&screen).contains(&ViewportCommand::Close));

    close_requested(&mut screen);
    assert!(shown(&screen, HEADING));
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);
    assert!(!shown(&screen, HEADING));
    assert_eq!(clean_stops(&mut screen), 0);
}

fn accepted(terminal: Option<StopTerminal>) -> StopUpdate {
    StopUpdate {
        decision: Some(StopFact::OwnerAccepted { observation: None }),
        terminal,
    }
}

fn sealed() -> StopTerminal {
    StopTerminal::Sealed {
        seal_id: AdminId::new("seal").unwrap(),
        seal_revision: Revision(9),
    }
}

fn ask_to_stop() -> Screen {
    let mut screen = started(|_| ());
    close_requested(&mut screen);
    screen
        .harness
        .get_by_label_contains("Stop core and close")
        .click();
    screen.harness.run_steps(2);
    screen
}

fn observe(screen: &Screen, update: StopUpdate) {
    screen
        .shared
        .lock()
        .unwrap()
        .clean_stop
        .observe(update, false);
}

// Given: the question asked
// When: "Stop core and close" is pressed, the core accepts, then seals the stop
// Then: the clean stop is asked once, the window stays with a stopping state, offering to
//       close without waiting, and closes only on the seal
#[test]
fn stopping_the_core_closes_the_window_when_the_stop_is_sealed() {
    let mut screen = ask_to_stop();

    assert_eq!(clean_stops(&mut screen), 1);
    assert!(shown(&screen, "Asking the core to stop\u{2026}"));
    assert!(!commands(&screen).contains(&ViewportCommand::Close));
    screen.capture("close-3-asking");

    observe(&screen, accepted(None));

    assert!(!closes(&mut screen));
    assert!(shown(&screen, "Stopping the core\u{2026}"));
    assert!(shown(
        &screen,
        "This window closes when the core confirms the stop."
    ));
    assert!(shown(&screen, "The stop request stays with the core."));
    assert!(
        screen
            .harness
            .query_by_label_contains("Close window without waiting")
            .is_some()
    );
    screen.capture("close-3-stopping");

    observe(&screen, accepted(Some(sealed())));

    assert!(closes(&mut screen));
}

// Given: the stop asked and accepted
// When: it ends unsealed or unconfirmed, or the connection is lost before it ends
// Then: the window stays and shows the outcome, offering to close the window but not to
//       stop again
#[test]
fn a_stop_without_a_confirmed_seal_keeps_the_window_open_with_the_outcome() {
    const UNCONFIRMED: &str = "The core stop is unconfirmed. Check recovery on the next start.";
    let reason = StopTerminalReason::SealNotCommitted;
    for (terminal, message, capture) in [
        (
            Some(StopTerminal::Unsealed { reason }),
            "Clean stop was not sealed (SealNotCommitted). Check recovery on the next start.",
            "close-6-unsealed",
        ),
        (
            Some(StopTerminal::Unconfirmed { reason }),
            UNCONFIRMED,
            "close-7-unconfirmed",
        ),
        (None, UNCONFIRMED, "close-8-connection-lost"),
    ] {
        let mut screen = ask_to_stop();
        observe(&screen, accepted(None));
        screen.harness.run_steps(2);

        match terminal {
            Some(terminal) => observe(&screen, accepted(Some(terminal))),
            None => {
                let mut shared = screen.shared.lock().unwrap();
                assert!(shared.clean_stop.suppress_relaunch());
                shared.connected = false;
            }
        }

        assert!(!closes(&mut screen), "{capture}");
        assert!(shown(&screen, message), "{capture}");
        assert!(!shown(&screen, "Stopping the core\u{2026}"), "{capture}");
        assert!(
            screen
                .harness
                .query_by_label_contains("Stop core and close")
                .is_none(),
            "{capture}"
        );
        screen.capture(capture);
        screen
            .harness
            .get_by_label_contains("Close window only")
            .click();
        assert!(closes(&mut screen), "{capture}");
    }
}

// Given: the stop asked, and a window eframe draws no frame for (covered or minimized)
// When: the stop is sealed
// Then: the window closes
#[test]
fn a_sealed_stop_closes_a_window_that_draws_no_frame() {
    let mut screen = ask_to_stop();
    observe(&screen, accepted(Some(sealed())));
    let ctx = screen.harness.ctx.clone();

    let state = screen.harness.state_mut();
    let output = ctx.run_logic(&egui::RawInput::default(), |ctx| state.logic(ctx));

    assert!(output.viewport_commands[&ViewportId::ROOT].contains(&ViewportCommand::Close));
}

// Given: the stop asked and not yet accepted
// When: "Close window without waiting" is pressed
// Then: the window closes; the request was asked once and is not withdrawn
#[test]
fn the_window_can_be_closed_without_waiting_for_the_stop() {
    let mut screen = started(|_| ());
    close_requested(&mut screen);
    screen
        .harness
        .get_by_label_contains("Stop core and close")
        .click();
    screen.harness.run_steps(2);

    screen
        .harness
        .get_by_label_contains("Close window without waiting")
        .click();

    assert!(closes(&mut screen));
    assert_eq!(clean_stops(&mut screen), 1);
}

// Given: the stop asked
// When: the core refuses it
// Then: the window stays, says the core did not stop with the core's reason, and offers
//       only closing the window or cancelling
#[test]
fn a_refused_stop_keeps_the_window_open_with_the_reason() {
    let mut screen = started(|_| ());
    close_requested(&mut screen);
    screen
        .harness
        .get_by_label_contains("Stop core and close")
        .click();
    screen.harness.run_steps(2);

    screen
        .shared
        .lock()
        .unwrap()
        .clean_stop
        .refuse("another stop is in progress".into(), false);
    screen.harness.run_steps(2);

    assert!(shown(
        &screen,
        "The core did not stop: another stop is in progress."
    ));
    assert!(!commands(&screen).contains(&ViewportCommand::Close));
    assert!(
        screen
            .harness
            .query_by_label_contains("Stop core and close")
            .is_none()
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("Close window only")
            .is_some()
    );
    screen.capture("close-4-refused");
}

// Given: a window that is not connected to the core
// Then: "Stop core and close" is disabled, "Close window only" is not, and no row of work
//       is shown
#[test]
fn without_a_connection_the_core_cannot_be_stopped_from_the_question() {
    let mut screen = started(|shared| shared.connected = false);
    close_requested(&mut screen);

    assert!(
        screen
            .harness
            .get_by_label_contains("Stop core and close")
            .accesskit_node()
            .is_disabled()
    );
    assert!(shown(&screen, "Not connected to the core"));
    assert!(!shown(&screen, "1 thread running"));
    screen.capture("close-2-disconnected");
    screen
        .harness
        .get_by_label_contains("Close window only")
        .click();
    assert!(closes(&mut screen));
}

// Given: a connected core that offers no safe restart
// Then: "Stop core and close" is disabled, and pressing it sends nothing
#[test]
fn a_core_without_safe_restart_cannot_be_stopped_from_the_question() {
    let mut screen = started(|shared| {
        shared
            .capabilities
            .retain(|cap| *cap != Capability::SafeRestart);
    });
    close_requested(&mut screen);

    let stop = screen.harness.get_by_label_contains("Stop core and close");
    assert!(stop.accesskit_node().is_disabled());
    stop.click();
    screen.harness.run_steps(2);
    assert_eq!(clean_stops(&mut screen), 0);
    assert!(shown(&screen, HEADING));
}

// Given: a connected core with nothing running and nothing waiting
// Then: the question has no rows of work
#[test]
fn a_core_with_no_work_has_no_rows_of_it() {
    let mut screen = started(|shared| {
        for thread in shared.cache.threads.values_mut() {
            thread.state = workbench_protocol::views::ThreadState::Idle;
        }
    });
    close_requested(&mut screen);

    assert!(shown(&screen, HEADING));
    for label in [
        "0 threads running",
        "1 thread running",
        "1 waiting for you",
        "0 waiting for you",
    ] {
        assert!(!shown(&screen, label), "{label}");
    }
}

// Given: the connected window, for which eframe calls only `logic` (it is covered or
//        minimized, so no frame is drawn)
// When: the window's close button is pressed
// Then: the close is cancelled, the window is brought back and the question is asked on the
//       next frame; nothing closes without it
#[test]
fn a_close_request_met_without_a_frame_is_still_asked() {
    let mut screen = started(|_| ());
    let mut input = egui::RawInput::default();
    input
        .viewports
        .entry(ViewportId::ROOT)
        .or_default()
        .events
        .push(ViewportEvent::Close);
    let ctx = screen.harness.ctx.clone();

    let state = screen.harness.state_mut();
    let output = ctx.run_logic(&input, |ctx| state.logic(ctx));

    let commands = &output.viewport_commands[&ViewportId::ROOT];
    assert!(commands.contains(&ViewportCommand::CancelClose));
    assert!(commands.contains(&ViewportCommand::Minimized(false)));
    assert!(commands.contains(&ViewportCommand::Focus));
    assert!(!commands.contains(&ViewportCommand::Close));
    screen.harness.run_steps(3);
    assert!(shown(&screen, HEADING));
}

// Given: the core was stopped from the Core dialog (it took the stop) and the window is still open
// When: the window's close button is pressed
// Then: the question offers "Close window", not "Close window only" (the core is not left running),
//       and it closes the window with no further stop asked
#[test]
fn after_the_core_was_stopped_the_window_is_simply_closed() {
    let mut screen = started(|_| ());
    screen.shared.lock().unwrap().clean_stop.observe(
        StopUpdate {
            decision: Some(StopFact::OwnerAccepted { observation: None }),
            terminal: None,
        },
        false,
    );
    close_requested(&mut screen);

    assert!(shown(&screen, HEADING));
    assert!(
        screen
            .harness
            .query_by_label_contains("Close window only")
            .is_none()
    );
    assert!(shown(&screen, "The core accepted the stop request."));
    assert!(!shown(
        &screen,
        "The core keeps running unless you stop it."
    ));
    screen.capture("close-5-core-stopped");
    screen.harness.get_by_label_contains("Close window").click();
    assert!(closes(&mut screen));
    assert_eq!(clean_stops(&mut screen), 0);
}

// Given: an Update whose new window took over
// When: the Update closes this window, and the close comes back as the root's close event
// Then: the window closes without the question and asks the core for no stop of its own
#[test]
fn an_update_that_handed_over_closes_the_window_without_asking() {
    let mut screen = started(|_| ());
    screen.shared.lock().unwrap().update.close_window = true;
    assert!(closes(&mut screen));

    let back = close_requested(&mut screen);

    assert!(!back.contains(&ViewportCommand::CancelClose));
    assert!(!shown(&screen, HEADING));
    assert_eq!(clean_stops(&mut screen), 0);
}
