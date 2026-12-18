use agents::Role;

fn prompt(role: Role, category: Option<&str>) -> String {
    runtime::prompt::build_catalog(&runtime::prompt::CatalogBuildInput {
        config: &config::Config::default(),
        user_presets_dir: None,
        available_agents: &[],
        available_skills: &[],
    })
    .expect("production catalog")
    .system_prompt_for(role, category, "generic")
    .unwrap_or_else(|error| panic!("{role:?} {category:?}: {error}"))
}

#[test]
fn module_fix_overlay_is_selected_only_for_the_module_fix_worker() {
    let overlay = "# Module-fix カテゴリオーバーレイ";
    assert_eq!(
        prompt(Role::Worker, Some("module-fix"))
            .matches(overlay)
            .count(),
        1
    );

    for category in [None, Some("quick"), Some("wide"), Some("focused")] {
        assert!(
            !prompt(Role::Worker, category).contains(overlay),
            "{category:?}"
        );
    }
    assert!(!prompt(Role::Orchestrator, None).contains(overlay));
}
