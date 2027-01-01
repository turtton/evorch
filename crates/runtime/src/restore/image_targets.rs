//! The saved record of the image targets a run is not offered (issue #1956).
//!
//! Each target has its own presence marker: a run that hides the target saves `true`, and an
//! absent field means the target is offered. The value is never decoded into a type, so no
//! saved record fails to load because of it.

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::RunId;
use crate::compose::FrozenImageTargets;

/// A marker as the descriptor stores it. Any value that is present hides the target, and is
/// written back as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SavedImageTargetMarker(pub Value);

/// Deserializes a field that is present (also as `null`) into `Some`, so that only an absent
/// field is `None`. Use with `#[serde(default, deserialize_with = "...")]`.
pub fn deserialize_present<'de, D>(
    deserializer: D,
) -> Result<Option<SavedImageTargetMarker>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(|value| Some(SavedImageTargetMarker(value)))
}

/// The markers of one run, as saved.
#[derive(Debug, Clone, Default)]
pub(crate) struct SavedImageTargets {
    pub(crate) multimodal_looker: Option<SavedImageTargetMarker>,
    pub(crate) worker_visual: Option<SavedImageTargetMarker>,
}

impl SavedImageTargets {
    /// The markers of a new run that is not offered `hidden`.
    pub(crate) fn hiding(hidden: FrozenImageTargets) -> Self {
        let marker = |hidden: bool| hidden.then_some(SavedImageTargetMarker(Value::Bool(true)));
        Self {
            multimodal_looker: marker(hidden.multimodal_looker),
            worker_visual: marker(hidden.worker_visual),
        }
    }

    pub(crate) fn hidden(&self) -> FrozenImageTargets {
        FrozenImageTargets {
            multimodal_looker: self.multimodal_looker.is_some(),
            worker_visual: self.worker_visual.is_some(),
        }
    }

    /// Warns when a restored run's marker holds something other than `true`. The target stays
    /// hidden and the run goes on.
    pub(crate) fn report_unreadable(&self, run_id: RunId, bus: &EventBus) {
        let unreadable: Vec<_> = [
            ("multimodal_looker", &self.multimodal_looker),
            ("worker visual", &self.worker_visual),
        ]
        .into_iter()
        .filter(|(_, marker)| {
            marker
                .as_ref()
                .is_some_and(|marker| marker.0 != Value::Bool(true))
        })
        .map(|(target, _)| target)
        .collect();
        if unreadable.is_empty() {
            return;
        }
        bus.emit(Event::new(DiagnosticEvent {
            source: "runtime::restore".into(),
            severity: DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::SAVED_IMAGE_TARGET_MARKER_UNREADABLE.into(),
            detail: format!(
                "the saved delegation marker of this run is unreadable; it stays not offered: {}",
                unreadable.join(", ")
            ),
            run_id: Some(run_id.to_string()),
            thread_id: None,
            call_id: None,
        }));
    }
}
