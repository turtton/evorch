use agents::Role;

// The position of `role` in `Role::ALL`. The match has no wildcard, so adding a role fails to
// compile here until it is listed in `ALL` too.
fn position(role: Role) -> usize {
    match role {
        Role::Orchestrator => 0,
        Role::Explorer => 1,
        Role::Worker => 2,
        Role::Reviewer => 3,
        Role::WebResearcher => 4,
        Role::Planner => 5,
        Role::Advisor => 6,
        Role::MultimodalLooker => 7,
        Role::Evaluator => 8,
    }
}

#[test]
fn every_role_is_listed_once_and_found_by_its_settings_key() {
    for (index, role) in Role::ALL.into_iter().enumerate() {
        assert_eq!(position(role), index);
        assert_eq!(Role::from_config_key(role.config_key()), Some(role));
    }
    assert_eq!(Role::from_config_key("compactor"), None);
    assert_eq!(Role::from_config_key("Worker"), None);
}
