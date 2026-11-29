use super::view_fixture::{category, role, view};
use gui::model::role_settings::{ROLES, RoleSettingsModel};

// Given: a view in which the core offers the reviewer two categories and the worker none
// When: the roles are seeded
// Then: the screen offers exactly the categories the view lists, for the role that has them;
// it keeps no registry of its own
#[test]
fn editor_categories_are_the_ones_the_view_offers() {
    let mut reviewer = role("reviewer", &[]);
    reviewer.categories = vec![
        category("plan-review", &[]),
        category("tool-execution", &[]),
    ];
    let model = RoleSettingsModel::seed_from_view(&view(vec![], vec![], vec![reviewer]));
    assert_eq!(
        model.categories_of("reviewer"),
        ["plan-review", "tool-execution"]
    );
    assert!(model.categories_of("worker").is_empty());
    assert!(ROLES.iter().any(|role| role.address == "reviewer"));
}
