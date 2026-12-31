use std::collections::BTreeMap;

use super::{Refusal, refusal_before_write};
use crate::cloud_exec::CloudInterruptionLedger;
use crate::restore::RunRestoreDescriptor;

fn descriptor(ledger: Option<CloudInterruptionLedger>) -> RunRestoreDescriptor {
    let mut descriptor: RunRestoreDescriptor = serde_json::from_value(serde_json::json!({
        "role": "Worker",
        "name": null,
        "parent_run_id": null,
        "interactive": true,
        "keep_alive": false,
        "category": null,
        "load_skills": [],
        "model_preference": null,
        "restorable": true,
        "non_restorable_reason": null,
        "interrupted_tool_calls": [],
        "selected_model": null,
        "tool_names": [],
        "project_root": null,
    }))
    .unwrap();
    descriptor.cloud_interruptions = ledger;
    descriptor
}

fn ledger(run_id: &str, calls: &[&str]) -> CloudInterruptionLedger {
    CloudInterruptionLedger {
        run_id: run_id.into(),
        calls: calls
            .iter()
            .map(|call| ((*call).to_owned(), format!("interruption-{call}")))
            .collect::<BTreeMap<_, _>>(),
    }
}

#[test]
fn only_a_run_with_a_ledger_can_be_refused() {
    let reserved = "cloud-recovery-x";

    let without = descriptor(None);
    for prompt in [None, Some("message"), Some(reserved)] {
        assert_eq!(refusal_before_write("run", &without, prompt), None);
    }

    let own = descriptor(Some(ledger("run", &["A"])));
    assert_eq!(refusal_before_write("run", &own, None), None);
    assert_eq!(refusal_before_write("run", &own, Some("message")), None);
    assert_eq!(
        refusal_before_write("run", &own, Some(reserved)),
        Some(Refusal::ReservedPromptId)
    );

    assert_eq!(
        refusal_before_write("run", &descriptor(Some(ledger("other", &["A"]))), None),
        Some(Refusal::LedgerOfAnotherRun)
    );
    assert_eq!(
        refusal_before_write("run", &descriptor(Some(ledger("run", &[]))), None),
        Some(Refusal::EmptyLedger)
    );
}
