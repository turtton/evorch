//! The reasoning pins of the runs one model serves (`providers::reasoning_pin`).
//!
//! The store belongs to the model that serves the runs and is carried over to the model that
//! replaces it on a reload, so a run's pin survives a reconfiguration. Nothing here reads a
//! saved record's content: [`providers::reasoning_pin::decode`] does, once, when a run is
//! restored. It does no I/O.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus};
use providers::reasoning_pin::{PinState, ReasoningPinCell, SavedReasoningPin, decode};

/// One pin cell per run, created when the run first asks for it.
#[derive(Clone, Default)]
pub struct ReasoningPins(Arc<Mutex<BTreeMap<String, ReasoningPinCell>>>);

impl ReasoningPins {
    pub fn new() -> Self {
        Self::default()
    }

    /// The run's cell: every request of the run, and the run's snapshots, share it.
    pub fn cell(&self, run_id: &str) -> ReasoningPinCell {
        self.lock().entry(run_id.to_owned()).or_default().clone()
    }

    /// The record to save with the run, or `None` when nothing was pinned or recorded.
    pub fn snapshot(&self, run_id: &str) -> Option<SavedReasoningPin> {
        self.lock().get(run_id).and_then(ReasoningPinCell::snapshot)
    }

    /// Takes a restored run's saved record (`None` when the run was saved without one) as the
    /// run's state. A record that cannot be read is kept as it is, and reported (a warning
    /// with the run and the kind of damage) so the person can see why an explicit effort is
    /// refused; it never stops the run or any other run from being restored.
    pub fn seed(&self, run_id: &str, saved: Option<&SavedReasoningPin>, bus: Option<&EventBus>) {
        let state = saved.map_or(PinState::Absent, decode);
        if let (PinState::Unreadable { why, .. }, Some(bus)) = (&state, bus) {
            bus.emit(Event::new(DiagnosticEvent {
                source: "runtime::compose".into(),
                severity: DiagnosticSeverity::Warning,
                code: event_bus::event::diagnostic_codes::REASONING_PIN_UNREADABLE.into(),
                detail: format!(
                    "the saved reasoning settings of this run are unreadable ({why}); an explicit effort is refused until it is changed"
                ),
                run_id: Some(run_id.to_owned()),
                thread_id: None,
                call_id: None,
            }));
        }
        if state != PinState::Absent || saved.is_some() {
            self.cell(run_id).seed(state);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ReasoningPinCell>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
