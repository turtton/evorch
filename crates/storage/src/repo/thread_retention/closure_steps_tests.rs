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
