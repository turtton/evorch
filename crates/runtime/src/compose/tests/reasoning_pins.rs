//! A run's saved reasoning pin: how restoring reads it, what an unreadable record does (and does
//! not) stop, and that no path that saves a descriptor again changes the record.

use event_bus::{DiagnosticSeverity, EventKind};
use providers::reasoning_pin::{
    PinKey, PinState, ReasoningPin, ReasoningPinCell, SavedReasoningPin,
};
use serde_json::{Value, json};

use super::*;
use crate::compose::ReasoningPins;
use crate::restore::{RestoredState, RunRestoreDescriptor};

fn pin() -> ReasoningPin {
    ReasoningPin {
        profile: "claude".into(),
        model: "claude-sonnet-4-6".into(),
        effort: Some("high".into()),
        thinking: Some(json!({"type": "adaptive", "display": "summarized"})),
        output_config: Some(json!({"effort": "high"})),
        default_temperature: true,
    }
}

fn saved(pin: &ReasoningPin) -> SavedReasoningPin {
    let cell = ReasoningPinCell::default();
    cell.set(pin.clone());
    cell.snapshot().unwrap()
}

// Given: runs whose saved records are a pin, a blocked key, nothing, `null`, an unknown version
//        and a damaged value
// When: they are seeded into one store
// Then: each readable record is the run's state, an absent one leaves the run untouched, and each
//       unreadable one is reported once with its run and kind and kept as it was, while every
//       other run is seeded as usual
#[test]
fn an_unreadable_record_is_reported_and_stops_no_other_run() {
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    let store = ReasoningPins::new();
    let blocked = ReasoningPinCell::default();
    blocked.block(PinKey {
        profile: "claude".into(),
        model: "claude-sonnet-4-6".into(),
        effort: Some("max".into()),
    });
    let unreadable = [
        ("null", json!(null)),
        ("future", json!({"v": 99})),
        ("damaged", json!({"v": 1, "pin": {"profile": "claude"}})),
    ];
    store.seed("pinned", Some(&saved(&pin())), Some(&bus));
    store.seed("blocked", blocked.snapshot().as_ref(), Some(&bus));
    store.seed("absent", None, Some(&bus));
    for (run, record) in &unreadable {
        store.seed(run, Some(&SavedReasoningPin(record.clone())), Some(&bus));
    }

    assert!(matches!(store.cell("pinned").state(), PinState::Pinned(_)));
    assert!(matches!(
        store.cell("blocked").state(),
        PinState::Blocked(_)
    ));
    assert_eq!(store.cell("absent").state(), PinState::Absent);
    assert_eq!(store.snapshot("absent"), None);
    for (run, record) in &unreadable {
        assert!(matches!(
            store.cell(run).state(),
            PinState::Unreadable { .. }
        ));
        // Saved again, an unreadable record is written back exactly as it was.
        assert_eq!(
            store.snapshot(run),
            Some(SavedReasoningPin(record.clone())),
            "{run}"
        );
    }
    let warnings: Vec<_> = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic) => Some(diagnostic),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), unreadable.len());
    for ((run, _), warning) in unreadable.iter().zip(&warnings) {
        assert_eq!(warning.severity, DiagnosticSeverity::Warning);
        assert_eq!(warning.code, "ReasoningPinUnreadable");
        assert_eq!(warning.run_id.as_deref(), Some(*run));
    }
}

fn record(reasoning_pin: Option<&Value>) -> storage::RunContextRecord {
    let mut descriptor = json!({
        "role": "orchestrator", "name": null, "parent_run_id": null, "interactive": false,
        "keep_alive": false, "category": null, "load_skills": [], "model_preference": null,
        "restorable": true, "non_restorable_reason": null,
    });
    if let Some(value) = reasoning_pin {
        descriptor["reasoning_pin"] = value.clone();
    }
    let descriptor: RunRestoreDescriptor = serde_json::from_value(descriptor).unwrap();
    let messages = vec![
        Message {
            role: MessageRole::System,
            content: vec![ContentBlock::Text {
                text: "instructions".into(),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "work".into(),
            }],
        },
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::Text {
                text: "done".into(),
            }],
        },
    ];
    storage::RunContextRecord {
        run_id: crate::RunId::new(1).to_string(),
        role: "orchestrator".into(),
        name: "orchestrator".into(),
        parent_run_id: None,
        config_json: serde_json::to_string(&descriptor).unwrap(),
        messages_json: serde_json::to_string(&messages).unwrap(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Done".into(),
        restorable: true,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    }
}

// Given: saved descriptors with no pin field, a pin, `null`, and a record of an unknown version
// When: each goes through every path that reads a descriptor and saves it again (restore, chat
//       recovery, fork seed)
// Then: an absent field stays absent and every present value, `null` included, comes out as it
//       went in, so one build's record is never rewritten by another
#[test]
fn the_record_is_carried_through_every_path_that_saves_a_descriptor_again() {
    let valid = serde_json::to_value(saved(&pin())).unwrap();
    for value in [None, Some(valid), Some(json!(null)), Some(json!({"v": 99}))] {
        let record = record(value.as_ref());
        let expected = value.clone().map(SavedReasoningPin);
        let restored = [
            RestoredState::from_record(&record).unwrap(),
            RestoredState::for_conversation(&record).unwrap(),
            RestoredState::for_fork_seed(&record, 2).unwrap(),
        ];
        for state in restored {
            assert_eq!(state.reasoning_pin, expected, "{value:?}");
        }
        let again: RunRestoreDescriptor = serde_json::from_str(
            &serde_json::to_string(
                &serde_json::from_str::<RunRestoreDescriptor>(&record.config_json).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(again.reasoning_pin, expected, "{value:?}");
    }
}

// Given: a store holding a run's pin
// When: a reload replaces the model that owns it
// Then: the replacement serves the run with the same pin
#[test]
fn a_replacement_model_adopts_the_pins_of_the_one_it_replaces() {
    let (before, _) = routed_model(Ok(response()), "model-a", None);
    before.pins().cell("run-1").set(pin());
    let (after, _) = routed_model(Ok(response()), "model-a", None);
    after.adopt_reasoning_pins(&before.reasoning_pins().unwrap());
    assert!(matches!(
        after.pins().cell("run-1").state(),
        PinState::Pinned(_)
    ));
    assert_eq!(
        after.pins().snapshot("run-1"),
        before.pins().snapshot("run-1")
    );
}
