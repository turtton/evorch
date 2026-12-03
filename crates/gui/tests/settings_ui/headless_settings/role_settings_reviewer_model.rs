use super::view_fixture::{category, role, view};
use gui::model::role_settings::{
    Binding, ChainEntry, ROLES, RoleSettingsModel, review_route_overlap,
};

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

fn entries(routes: &[&str]) -> Vec<ChainEntry> {
    routes
        .iter()
        .map(|route| ChainEntry::route(*route))
        .collect()
}

fn binding(models: &[&str], review: &[&str]) -> Binding {
    Binding {
        models: entries(models),
        review_models: entries(review),
        ..Binding::default()
    }
}

// Given: Worker drafts whose final-review chain shares a route with the model chain, directly,
//        through a category that inherits one side, or through the implicit `worker` route
// When: the overlap of the drafts is asked for
// Then: the shared route is named in exactly those cases, and an edit that removes it clears it
#[test]
fn a_shared_review_route_is_found_where_the_effective_chains_share_it() {
    let base = binding(&["sol", "opus"], &["opus"]);
    assert_eq!(review_route_overlap(&base, None).as_deref(), Some("opus"));
    let fixed = binding(&["sol", "opus"], &["alias"]);
    assert_eq!(review_route_overlap(&fixed, None), None);
    assert_eq!(review_route_overlap(&binding(&[], &[]), None), None);

    let inherits_all = Binding::default();
    assert_eq!(
        review_route_overlap(&base, Some(&inherits_all)).as_deref(),
        Some("opus")
    );
    let own_models = binding(&["sol"], &[]);
    assert_eq!(review_route_overlap(&base, Some(&own_models)), None);
    let own_review = binding(&[], &["sol"]);
    assert_eq!(
        review_route_overlap(&base, Some(&own_review)).as_deref(),
        Some("sol")
    );

    assert_eq!(
        review_route_overlap(&binding(&[], &["worker"]), None).as_deref(),
        Some("worker")
    );
    assert_eq!(review_route_overlap(&binding(&[], &["opus"]), None), None);
}
