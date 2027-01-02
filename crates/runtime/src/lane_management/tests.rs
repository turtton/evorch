use super::lead_to_schedule;

// Given: a committed management operation of a lane with or without a lead
// When: the runtime decides whose deliveries to schedule
// Then: only this call's own change schedules, for a new lead or a new notice of this core
#[test]
fn a_lead_is_scheduled_only_for_a_new_local_withdrawal_notice() {
    let lead = Some("lead");
    assert_eq!(lead_to_schedule(lead, true, false, false, true), lead);
    assert_eq!(lead_to_schedule(lead, true, false, true, false), lead);
    // Nothing was withdrawn, or the notice went to the journal or into a record.
    assert_eq!(lead_to_schedule(lead, true, false, false, false), None);
    assert_eq!(lead_to_schedule(lead, true, true, true, true), None);
    assert_eq!(lead_to_schedule(lead, false, false, true, true), None);
    assert_eq!(lead_to_schedule(None, true, false, true, true), None);
}
