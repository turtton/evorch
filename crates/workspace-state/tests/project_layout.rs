use serde_json::{Value, json};
use tempfile::tempdir;
use workspace_state::{
    CategoryEdit, LayoutEdit, LayoutError, LayoutSlot, ProjectCategory, ProjectId, ProjectLayout,
    SidebarDocument, SidebarState, SidebarStore, ThreadId,
};

fn id(value: &str) -> ProjectId {
    ProjectId::new(value)
}

fn base(entries: &[(&str, &str)]) -> Vec<(ProjectId, String)> {
    entries
        .iter()
        .map(|(project, name)| (id(project), (*name).to_owned()))
        .collect()
}

fn ids(values: &[&str]) -> Vec<ProjectId> {
    values.iter().map(|value| id(value)).collect()
}

fn saved(uncategorized: &[&str], categories: &[(&str, &str, &[&str])]) -> LayoutSlot {
    LayoutSlot::Saved(ProjectLayout {
        uncategorized: ids(uncategorized),
        categories: categories
            .iter()
            .map(|(category, name, projects)| ProjectCategory {
                id: (*category).to_owned(),
                name: (*name).to_owned(),
                projects: ids(projects),
            })
            .collect(),
    })
}

fn registered(sidebar: &mut SidebarState, dir: &std::path::Path, names: &[&str]) {
    for name in names {
        let root = dir.join(name);
        std::fs::create_dir_all(&root).unwrap();
        sidebar.add_project(id(name), *name, &root).unwrap();
    }
}

#[test]
fn unsaved_layout_lists_the_base_by_lowercase_name_then_id() {
    let sidebar = SidebarState::default();
    let arranged = sidebar.arrange_projects(&base(&[
        ("p3", "beta"),
        ("p1", "Beta"),
        ("p2", "alpha"),
        ("p4", "Zulu"),
    ]));
    assert_eq!(arranged.uncategorized, ids(&["p2", "p1", "p3", "p4"]));
    assert!(arranged.categories.is_empty());
    assert_eq!(arranged.unreadable, None);
}

#[test]
fn saved_layout_drops_what_the_base_lacks_and_places_the_rest_last() {
    let dir = tempdir().unwrap();
    let mut sidebar = SidebarState::default();
    registered(&mut sidebar, dir.path(), &["zed", "beta", "gone"]);
    sidebar.project_layout = saved(&["gone", "beta"], &[("cat-a", "Work", &["missing", "p9"])]);
    // `zed` is registered and unplaced; `core-b` and `core-a` are launch projects
    // that were never registered; `gone` is not in the base any more.
    let arranged = sidebar.arrange_projects(&base(&[
        ("beta", "beta"),
        ("zed", "zed"),
        ("core-b", "core-b"),
        ("core-a", "core-a"),
        ("p9", "nine"),
    ]));
    assert_eq!(
        arranged.uncategorized,
        ids(&["beta", "zed", "core-a", "core-b"])
    );
    assert_eq!(arranged.categories.len(), 1);
    assert_eq!(arranged.categories[0].projects, ids(&["p9"]));
}

#[test]
fn edit_saves_the_layout_with_fresh_random_category_ids() {
    let mut sidebar = SidebarState::default();
    let b = base(&[("a", "a"), ("b", "b"), ("c", "c")]);
    let edit = LayoutEdit {
        uncategorized: ids(&["c", "ghost"]),
        categories: (0..50)
            .map(|index| CategoryEdit {
                id: None,
                name: format!("  Group {index} "),
                projects: if index == 0 { ids(&["a"]) } else { vec![] },
            })
            .collect(),
    };
    assert_eq!(sidebar.set_project_layout(edit, &b), Ok(true));
    let LayoutSlot::Saved(layout) = &sidebar.project_layout else {
        panic!("saved")
    };
    assert_eq!(layout.uncategorized, ids(&["c"]));
    let mut seen = std::collections::BTreeSet::new();
    for category in &layout.categories {
        assert!(category.id.starts_with("cat-") && category.id.len() == 12);
        assert!(seen.insert(category.id.clone()));
    }
    assert_eq!(layout.categories[1].name, "Group 1");
    // `b` is left out of the edit, so it is listed last.
    assert_eq!(sidebar.arrange_projects(&b).uncategorized, ids(&["c", "b"]));
}

#[test]
fn edit_checks_names_ids_and_duplicates_and_reports_no_change_for_the_same_layout() {
    let mut sidebar = SidebarState::default();
    let b = base(&[("a", "a"), ("b", "b")]);
    let category = |id: Option<&str>, name: &str, projects: &[&str]| CategoryEdit {
        id: id.map(str::to_owned),
        name: name.to_owned(),
        projects: ids(projects),
    };
    let edit = |uncategorized: &[&str], categories: Vec<CategoryEdit>| LayoutEdit {
        uncategorized: ids(uncategorized),
        categories,
    };
    assert_eq!(
        sidebar.set_project_layout(edit(&[], vec![category(None, "  ", &[])]), &b),
        Err(LayoutError::EmptyName)
    );
    assert_eq!(
        sidebar.set_project_layout(edit(&[], vec![category(None, "a\nb", &[])]), &b),
        Err(LayoutError::InvalidName)
    );
    assert_eq!(
        sidebar.set_project_layout(edit(&[], vec![category(Some("cat-x"), "A", &[])]), &b),
        Err(LayoutError::UnknownCategory("cat-x".into()))
    );
    assert_eq!(
        sidebar.set_project_layout(edit(&["a"], vec![category(None, "A", &["a"])]), &b),
        Err(LayoutError::DuplicateProject("a".into()))
    );
    assert_eq!(sidebar.project_layout, LayoutSlot::Absent);

    sidebar
        .set_project_layout(edit(&["a"], vec![category(None, "A", &["b"])]), &b)
        .unwrap();
    let LayoutSlot::Saved(layout) = sidebar.project_layout.clone() else {
        panic!("saved")
    };
    let existing = layout.categories[0].id.clone();
    let same = || edit(&["a"], vec![category(Some(&existing), "A", &["b"])]);
    assert_eq!(sidebar.set_project_layout(same(), &b), Ok(false));
    let twice = edit(
        &[],
        vec![
            category(Some(&existing), "A", &[]),
            category(Some(&existing), "B", &[]),
        ],
    );
    assert_eq!(
        sidebar.set_project_layout(twice, &b),
        Err(LayoutError::DuplicateCategory(existing))
    );
}

#[test]
fn edit_replaces_an_unreadable_layout_and_never_reuses_its_ids() {
    let mut sidebar = SidebarState {
        project_layout: LayoutSlot::from_value(
            json!({"categories": [{"id": "cat-old", "name": "Old", "extra": 1}]}),
        ),
        ..SidebarState::default()
    };
    assert!(matches!(
        sidebar.project_layout,
        LayoutSlot::Unreadable { .. }
    ));
    let with_id = LayoutEdit {
        uncategorized: vec![],
        categories: vec![CategoryEdit {
            id: Some("cat-old".into()),
            name: "Old".into(),
            projects: vec![],
        }],
    };
    assert_eq!(
        sidebar.set_project_layout(with_id, &[]),
        Err(LayoutError::UnknownCategory("cat-old".into()))
    );
    let fresh = LayoutEdit {
        uncategorized: vec![],
        categories: vec![CategoryEdit {
            id: None,
            name: "New".into(),
            projects: vec![],
        }],
    };
    assert_eq!(sidebar.set_project_layout(fresh, &[]), Ok(true));
    let LayoutSlot::Saved(layout) = &sidebar.project_layout else {
        panic!("saved")
    };
    assert_ne!(layout.categories[0].id, "cat-old");
}

// W-reg-settle
#[test]
fn registering_settles_the_order_clients_saw_before_adding_the_new_project() {
    let b_before = base(&[("beta", "Beta"), ("core-x", "core-x")]);

    let mut saved_layout = SidebarState {
        project_layout: saved(&["beta"], &[]),
        ..SidebarState::default()
    };
    saved_layout.note_registered(&id("alpha"), &b_before);
    assert_eq!(
        saved_layout.project_layout,
        saved(&["beta", "core-x", "alpha"], &[])
    );

    let mut unsaved = SidebarState::default();
    unsaved.note_registered(&id("alpha"), &b_before);
    assert_eq!(
        unsaved.project_layout,
        saved(&["beta", "core-x", "alpha"], &[])
    );
}

#[test]
fn registering_a_project_the_base_already_had_keeps_its_place() {
    let b_before = base(&[("beta", "Beta"), ("core-x", "core-x"), ("zulu", "Zulu")]);

    let mut unsaved = SidebarState::default();
    unsaved.note_registered(&id("core-x"), &b_before);
    assert_eq!(unsaved.project_layout, LayoutSlot::Absent);

    let dir = tempdir().unwrap();
    let mut with_layout = SidebarState::default();
    registered(&mut with_layout, dir.path(), &["zulu"]);
    with_layout.project_layout = saved(&["beta"], &[]);
    // `core-x` is registered now. It was unregistered when the clients saw the order,
    // so it stays after the registered `zulu`.
    registered(&mut with_layout, dir.path(), &["core-x"]);
    with_layout.note_registered(&id("core-x"), &b_before);
    assert_eq!(
        with_layout.project_layout,
        saved(&["beta", "zulu", "core-x"], &[])
    );
}

#[test]
fn registering_leaves_an_unreadable_layout_as_it_is() {
    let mut sidebar = SidebarState::default();
    let slot = LayoutSlot::from_value(json!({"unknown": true}));
    sidebar.project_layout = slot.clone();
    sidebar.note_registered(&id("alpha"), &[]);
    assert_eq!(sidebar.project_layout, slot);
}

fn document_with(dir: &std::path::Path, layout: Option<Value>) -> (SidebarStore, Value) {
    let mut sidebar = SidebarState::default();
    registered(&mut sidebar, dir, &["one"]);
    sidebar
        .create_thread(ThreadId::new("t1"), id("one"), "Thread")
        .unwrap();
    let mut value = serde_json::to_value(SidebarDocument {
        sidebar,
        rest: [("user_messages".to_owned(), json!([]))]
            .into_iter()
            .collect(),
    })
    .unwrap();
    assert!(value.get("project_layout").is_none());
    if let Some(layout) = layout {
        value["project_layout"] = layout;
    }
    (SidebarStore::new(dir.join("sidebar.json")), value)
}

// W-anom
#[test]
fn an_unusable_layout_leaves_the_rest_of_the_sidebar_readable_and_is_kept() {
    let long_id = "x".repeat(65);
    let long_name = "n".repeat(257);
    let cases = [
        json!({"uncategorized": [], "categories": [], "surprise": 1}),
        json!({"uncategorized": "one"}),
        json!([]),
        json!(null),
        json!({"categories": [{"id": "", "name": "A"}]}),
        json!({"categories": [{"id": long_id, "name": "A"}]}),
        json!({"categories": [{"id": "c\u{1}", "name": "A"}]}),
        json!({"categories": [{"id": "a", "name": "A"}, {"id": "a", "name": "B"}]}),
        json!({"categories": [{"id": "a", "name": "  "}]}),
        json!({"categories": [{"id": "a", "name": long_name}]}),
        json!({"categories": [{"id": "a", "name": "A\nB"}]}),
        json!({"uncategorized": ["one"], "categories": [{"id": "a", "name": "A", "projects": ["one"]}]}),
        json!({"categories": [{"id": "a", "name": "A", "projects": ["x"]}, {"id": "b", "name": "B", "projects": ["x"]}]}),
    ];
    for raw in cases {
        let dir = tempdir().unwrap();
        let (store, value) = document_with(dir.path(), Some(raw.clone()));
        std::fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        let document = store.read_unlocked().unwrap();
        assert_eq!(document.sidebar.projects.len(), 1, "{raw}");
        assert_eq!(document.sidebar.threads.len(), 1, "{raw}");
        assert!(!document.rest.contains_key("project_layout"), "{raw}");
        assert!(document.rest.contains_key("user_messages"), "{raw}");
        let LayoutSlot::Unreadable { raw: kept, reason } = &document.sidebar.project_layout else {
            panic!("{raw} must be unreadable")
        };
        assert_eq!(kept, &raw);
        assert!(!reason.is_empty());

        // Another write keeps the stored value as it was.
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
        assert_eq!(written["project_layout"], raw);
    }
}

#[test]
fn a_layout_over_the_limits_or_with_unknown_projects_is_still_saved_data() {
    let categories: Vec<Value> = (0..200)
        .map(|index| json!({"id": format!("cat-{index}"), "name": format!("C{index}"), "projects": [format!("ghost-{index}")]}))
        .collect();
    let raw = json!({"uncategorized": ["nobody"], "categories": categories});
    let dir = tempdir().unwrap();
    let (store, value) = document_with(dir.path(), Some(raw));
    std::fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();
    let document = store.read_unlocked().unwrap();
    let LayoutSlot::Saved(layout) = &document.sidebar.project_layout else {
        panic!("a long layout is saved data, not an anomaly")
    };
    assert_eq!(layout.categories.len(), 200);
}

#[test]
fn a_saved_layout_round_trips_and_an_absent_one_is_not_written() {
    let dir = tempdir().unwrap();
    let (store, value) = document_with(dir.path(), None);
    std::fs::write(store.path(), serde_json::to_vec(&value).unwrap()).unwrap();
    let mut document = store.read_unlocked().unwrap();
    assert_eq!(document.sidebar.project_layout, LayoutSlot::Absent);
    document.sidebar.project_layout = saved(&["one"], &[("cat-a", "A", &[])]);
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    drop(lock);
    assert_eq!(store.read_unlocked().unwrap(), document);
    let written: Value = serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
    assert_eq!(
        written["project_layout"],
        json!({"uncategorized": ["one"], "categories": [{"id": "cat-a", "name": "A", "projects": []}]})
    );
}
