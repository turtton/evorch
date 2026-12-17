//! When the browser says a touch event happened. egui's touch events carry no time, so a frame
//! that draws late, or one pass that drains several events, would stamp them all with its own
//! time. The Web build listens for the same events on the window (capturing, so before eframe's
//! own listeners) and keeps the `timeStamp` of the latest of each kind; that is the clock of
//! `performance.now()`, which is also egui's `time` there. Anywhere else nothing is recorded and
//! the frame's time is used.
use std::cell::Cell;

/// Seconds, on the clock of egui's `input.time`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in crate::core_client::transcript) struct Stamps {
    pub start: Option<f64>,
    pub moved: Option<f64>,
    /// `pointerup`, `touchend` or `touchcancel`: whichever came last.
    pub release: Option<f64>,
}

thread_local! {
    static STAMPS: Cell<Stamps> = const {
        Cell::new(Stamps { start: None, moved: None, release: None })
    };
}

pub(super) fn stamps() -> Stamps {
    STAMPS.with(Cell::get)
}

#[cfg(test)]
pub(in crate::core_client::transcript) fn set(stamps: Stamps) {
    STAMPS.with(|cell| cell.set(stamps));
}

/// The time of an event that the frame at `frame` is told of: its own stamp if that is newer than
/// `after` (what was seen before) and not in the future, else the time of the frame.
pub(super) fn event_time(stamp: Option<f64>, after: f64, frame: f64) -> f64 {
    stamp
        .filter(|stamp| *stamp > after && *stamp <= frame)
        .unwrap_or(frame)
}

/// Starts recording, once. The listeners are passive and live as long as the page.
#[cfg(target_arch = "wasm32")]
pub(super) fn install() {
    use wasm_bindgen::{JsCast, closure::Closure};

    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if INSTALLED.replace(true) {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let options = web_sys::AddEventListenerOptions::new();
    options.set_capture(true);
    options.set_passive(true);
    type Record = fn(&mut Stamps, f64);
    let kinds: [(&str, Record); 5] = [
        ("touchstart", |stamps, time| stamps.start = Some(time)),
        ("touchmove", |stamps, time| stamps.moved = Some(time)),
        ("pointerup", |stamps, time| stamps.release = Some(time)),
        ("touchend", |stamps, time| stamps.release = Some(time)),
        ("touchcancel", |stamps, time| stamps.release = Some(time)),
    ];
    for (kind, record) in kinds {
        let listener = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
            STAMPS.with(|cell| {
                let mut stamps = cell.get();
                record(&mut stamps, event.time_stamp() / 1000.0);
                cell.set(stamps);
            });
        });
        let _ = window.add_event_listener_with_callback_and_add_event_listener_options(
            kind,
            listener.as_ref().unchecked_ref(),
            &options,
        );
        listener.forget();
    }
}
