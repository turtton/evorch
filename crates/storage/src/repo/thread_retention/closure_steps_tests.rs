//! The shape of `RUN_STEPS` that the online closure's own run expansion relies on.
use super::*;

#[test]
fn only_the_two_ledger_steps_read_the_usage_ledger_and_the_walk_comes_first() {
    assert!(matches!(RUN_STEPS[0], Step::Walk));
    let ledger: Vec<usize> = RUN_STEPS
        .iter()
        .enumerate()
        .filter(|(_, step)| matches!(step, Step::Paged(sql, _) if sql.contains("usage_requests")))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(ledger, RUN_LEDGER_STEPS.collect::<Vec<_>>());
}

#[test]
fn the_screen_walks_up_only_through_the_lineage_parent_and_the_managing_lead() {
    assert!(matches!(THREAD_STEPS[0], Step::ThreadOwn));
    assert!(matches!(
        &THREAD_STEPS[4],
        Step::Paged(sql, Yields::Thread) if sql.contains("lead_thread_id FROM lanes WHERE thread_id")
    ));
    assert_eq!(THREAD_UP_STEPS, [0..1, 4..5]);
}
