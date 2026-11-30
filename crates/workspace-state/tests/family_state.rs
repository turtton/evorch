//! The archive and pin state of a conversation family: one state per family, owned
//! by neither a version nor a child; converted once from the
//! older per-thread form.

use tempfile::TempDir;
use workspace_state::{
    FamilyUnresolved, LineageKind, ProjectId, SidebarState, ThreadId, ThreadLineage,
    sidebar_from_json_report,
};

fn id(name: &str) -> ThreadId {
    ThreadId::new(name)
}

/// `root` with a fork `fork`, a rewound version `v2` and an escalation `esc` of `fork`.
fn family(dir: &TempDir) -> SidebarState {
    let project = ProjectId::new("p");
    let mut sidebar = SidebarState::default();
    sidebar
        .add_project(project.clone(), "P", dir.path())
        .unwrap();
    for name in ["root", "other"] {
        sidebar
            .create_thread(id(name), project.clone(), name)
            .unwrap();
    }
    for (name, parent, kind) in [
        ("fork", "root", Some(LineageKind::Fork)),
        ("v2", "root", Some(LineageKind::Rewind)),
        ("esc", "fork", None),
    ] {
        sidebar
            .create_thread(id(name), project.clone(), name)
            .unwrap();
        let thread = sidebar.threads.last_mut().unwrap();
        thread.parent_thread_id = Some(id(parent));
        thread.lineage = kind.map(|kind| ThreadLineage { kind, point: None });
    }
    workspace_state::show_version(&mut sidebar.threads, &id("v2"));
    sidebar.refresh_derived();
    sidebar
}

fn state<'a>(
    states: &'a std::collections::BTreeMap<ThreadId, workspace_state::ResolvedState>,
    name: &str,
) -> &'a workspace_state::ResolvedState {
    &states[&id(name)]
}

#[test]
fn every_descendant_resolves_to_the_same_stable_family_key() {
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);

    let keys: Vec<_> = ["root", "fork", "v2", "esc"]
        .map(|name| sidebar.family_key(&id(name)).unwrap())
        .to_vec();
    // The key is the top ancestor, whichever version is shown.
    workspace_state::show_version(&mut sidebar.threads, &id("v2"));
    let shown: Vec<_> = ["root", "fork", "v2", "esc"]
        .map(|name| sidebar.family_key(&id(name)).unwrap())
        .to_vec();

    assert!(keys.iter().all(|key| key == &id("root")), "{keys:?}");
    assert_eq!(keys, shown);
    assert_eq!(sidebar.family_key(&id("other")).unwrap(), id("other"));
    assert_eq!(
        sidebar.family_members(&id("root")),
        [id("root"), id("fork"), id("v2"), id("esc")]
    );
}

#[test]
fn archiving_and_pinning_act_on_the_whole_family_and_number_their_own_series() {
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);

    // Archiving from any member reaches the family; the pin series is not touched.
    assert!(sidebar.set_family_archived(&id("esc"), true, 500).unwrap());
    let states = sidebar.resolve_states();
    for name in ["root", "fork", "v2", "esc"] {
        let state = state(&states, name);
        assert_eq!(
            (state.archived, state.archived_at, state.archive_revision),
            (true, Some(500), 1),
            "{name}"
        );
        assert_eq!((state.pinned, state.pin_revision), (false, 0), "{name}");
    }
    assert!(!state(&states, "other").archived);
    assert!(sidebar.threads.iter().filter(|t| t.archived).count() == 4);

    // The same edit again changes nothing and numbers nothing.
    assert!(!sidebar.set_family_archived(&id("root"), true, 900).unwrap());
    assert_eq!(sidebar.families[0].archive_revision, 1);

    // Pinning acts on the family too (past versions, forks and escalations). The family
    // is archived, so the pin restores it first: both series move, once each.
    assert!(sidebar.set_family_pinned(&id("v2"), true).unwrap());
    let states = sidebar.resolve_states();
    for name in ["root", "fork", "v2", "esc"] {
        let state = state(&states, name);
        assert_eq!(
            (state.pinned, state.pin_revision, state.archived),
            (true, 1, false),
            "{name}"
        );
        assert_eq!(
            (state.archived_at, state.archive_revision),
            (None, 2),
            "{name}"
        );
    }
    // Restoring an unarchived family changes nothing.
    assert!(!sidebar.set_family_archived(&id("fork"), false, 0).unwrap());

    // Archiving a pinned family drops the pin, and numbers the pin series on.
    assert!(sidebar.set_family_archived(&id("fork"), true, 700).unwrap());
    let archived = sidebar.resolve_states();
    for name in ["root", "fork", "v2", "esc"] {
        let state = state(&archived, name);
        assert_eq!(
            (state.archived, state.archived_at, state.archive_revision),
            (true, Some(700), 3),
            "{name}"
        );
        assert_eq!((state.pinned, state.pin_revision), (false, 2), "{name}");
    }
    assert!(
        sidebar
            .threads
            .iter()
            .all(|t| t.archived != t.pinned || t.id == id("other"))
    );

    // Restoring clears the time and numbers on.
    sidebar.set_family_archived(&id("fork"), false, 0).unwrap();
    let restored = sidebar.resolve_states();
    assert_eq!(
        (
            state(&restored, "root").archived,
            state(&restored, "root").archived_at,
            state(&restored, "root").archive_revision
        ),
        (false, None, 4)
    );
}

#[test]
fn a_pinned_and_archived_family_is_restored_whatever_made_it_so() {
    // Given: a family that carries both an archive and a pin (an older file, or a merge
    // of two edits made on different sides)
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    sidebar.set_family_archived(&id("root"), true, 500).unwrap();
    sidebar.families[0].pinned = true;
    sidebar.families[0].pin_revision = 4;

    // When: the derived state is recomputed (every load and every edit does)
    sidebar.refresh_derived();

    // Then: the pin stays and the archive is undone with a newer archive revision
    let states = sidebar.resolve_states();
    for name in ["root", "fork", "v2", "esc"] {
        let state = state(&states, name);
        assert_eq!(
            (
                state.pinned,
                state.pin_revision,
                state.archived,
                state.archived_at
            ),
            (true, 4, false, None),
            "{name}"
        );
        assert_eq!(state.archive_revision, 2, "{name}");
    }
    assert!(sidebar.threads.iter().all(|t| !t.archived));

    // And: the invariant holds on every later recomputation, without renumbering
    sidebar.refresh_derived();
    assert_eq!(sidebar.resolve_states()[&id("root")].archive_revision, 2);
}

#[test]
fn adding_a_member_or_showing_a_version_changes_no_state() {
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    sidebar.set_family_archived(&id("root"), true, 500).unwrap();
    let before = sidebar.families.clone();

    // A new fork joins the family; another version is shown.
    sidebar
        .create_thread(id("late"), ProjectId::new("p"), "late")
        .unwrap();
    sidebar.threads.last_mut().unwrap().parent_thread_id = Some(id("v2"));
    sidebar.refresh_derived();
    workspace_state::show_version(&mut sidebar.threads, &id("v2"));
    sidebar.refresh_derived();

    // The state is the same one, and the new member reads it.
    assert_eq!(sidebar.families, before);
    let late = &sidebar.threads.iter().find(|t| t.id == id("late")).unwrap();
    assert!(late.archived && !late.pinned);
    assert_eq!(late.archived_at, Some(500));
}

#[test]
fn derived_fields_are_not_saved_and_families_are_saved_once() {
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    sidebar.set_family_archived(&id("root"), true, 500).unwrap();

    let json = serde_json::to_value(&sidebar).unwrap();

    assert!(json["threads"][0].get("archived").is_none(), "{json}");
    assert!(json["threads"][0].get("pinned").is_none());
    assert_eq!(json["families"].as_array().unwrap().len(), 1);
    assert_eq!(json["families"][0]["key"], "root");
    assert_eq!(json["version"], 2);
    // And a roundtrip through the loader gives the same sidebar.
    let (loaded, report) =
        sidebar_from_json_report(&serde_json::to_string(&json).unwrap()).unwrap();
    assert!(report.is_none());
    assert_eq!(loaded, sidebar);
}

#[test]
fn an_unresolvable_family_has_no_state_and_cannot_be_archived() {
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    let project = ProjectId::new("p");
    for (name, parent) in [
        ("orphan", "gone"),
        ("loop-a", "loop-b"),
        ("loop-b", "loop-a"),
    ] {
        sidebar
            .create_thread(id(name), project.clone(), name)
            .unwrap();
        sidebar.threads.last_mut().unwrap().parent_thread_id = Some(id(parent));
    }
    sidebar.refresh_derived();

    let states = sidebar.resolve_states();
    assert_eq!(
        state(&states, "orphan").family,
        Err(FamilyUnresolved::MissingParent {
            thread: id("orphan"),
            parent: id("gone")
        })
    );
    assert!(matches!(
        state(&states, "loop-a").family,
        Err(FamilyUnresolved::Cycle { .. })
    ));
    // Not archived, not pinned, nothing to project, nothing to edit.
    for name in ["orphan", "loop-a", "loop-b"] {
        let unresolved = state(&states, name);
        assert!(!unresolved.archived && !unresolved.pinned && !unresolved.is_resolved());
        assert!(sidebar.set_family_archived(&id(name), true, 1).is_err());
        assert!(sidebar.set_family_pinned(&id(name), true).is_err());
    }
    assert_eq!(sidebar.unresolved_threads().len(), 3);
    // The resolved families are not affected.
    assert!(state(&states, "root").is_resolved());
}

/// The older form: every thread keeps an archive and a pin of its own.
fn legacy(dir: &TempDir, edit: impl FnOnce(&mut serde_json::Value)) -> String {
    let sidebar = family(dir);
    let mut json = serde_json::to_value(&sidebar).unwrap();
    json["version"] = 1.into();
    json.as_object_mut().unwrap().remove("families");
    edit(&mut json);
    serde_json::to_string(&json).unwrap()
}

fn set(json: &mut serde_json::Value, name: &str, key: &str, value: impl Into<serde_json::Value>) {
    let thread = json["threads"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|thread| thread["id"] == name)
        .unwrap();
    thread[key] = value.into();
}

#[test]
fn an_older_sidebar_is_converted_once_a_mixed_family_is_not_archived_and_no_time_is_made() {
    let dir = TempDir::new().unwrap();
    let json = legacy(&dir, |json| {
        // The root and one fork were archived (with a time); the rest of the family was
        // not (a version made later). "other" is archived without a time (legacy).
        for name in ["root", "fork"] {
            set(json, name, "archived", true);
            set(json, name, "archived_at", 777);
            set(json, name, "archive_revision", 4);
        }
        set(json, "other", "archived", true);
    });

    let (sidebar, report) = sidebar_from_json_report(&json).unwrap();

    let report = report.expect("an older file is converted");
    assert_eq!(
        (
            report.families,
            report.archived,
            report.mixed,
            report.unresolved
        ),
        (2, 1, 1, 0)
    );
    let states = sidebar.resolve_states();
    // The mixed family is not archived, and has no time.
    for name in ["root", "fork", "v2", "esc"] {
        assert!(!state(&states, name).archived, "{name}");
        assert_eq!(state(&states, name).archived_at, None, "{name}");
        // Its revision is above everything its members carried.
        assert!(state(&states, name).archive_revision > 4, "{name}");
    }
    // The legacy archive without a time stays an archive without a time.
    let other = state(&states, "other");
    assert!(other.archived);
    assert_eq!(other.archived_at, None);
    assert_eq!(sidebar.version, 2);
    // Converting again does nothing: the file is the new form.
    let saved = serde_json::to_string(&sidebar).unwrap();
    assert!(sidebar_from_json_report(&saved).unwrap().1.is_none());
}

#[test]
fn a_pin_of_any_member_pins_the_family_and_restores_it_when_every_member_was_archived() {
    let dir = TempDir::new().unwrap();
    let json = legacy(&dir, |json| {
        for (name, at) in [("root", 100), ("fork", 300), ("v2", 200)] {
            set(json, name, "archived", true);
            set(json, name, "archived_at", at);
        }
        set(json, "esc", "archived", true);
        set(json, "fork", "pinned", true);
        set(json, "fork", "pin_revision", 9);
    });

    let (sidebar, report) = sidebar_from_json_report(&json).unwrap();

    assert_eq!(report.unwrap().mixed, 0);
    let states = sidebar.resolve_states();
    for name in ["root", "fork", "v2", "esc"] {
        let state = state(&states, name);
        // Archiving and pinning exclude each other: the pin wins and the family is
        // restored, numbered above everything its members carried.
        assert!(state.pinned && !state.archived, "{name}");
        assert_eq!(state.archived_at, None, "{name}");
        assert!(state.pin_revision > 9, "{name}");
        assert!(state.archive_revision > 1, "{name}");
    }
}

#[test]
fn raising_revisions_above_the_projection_gives_the_sidebars_state_the_last_word() {
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    sidebar.set_family_archived(&id("root"), true, 10).unwrap();
    // The database projection of "fork" is at revision 7 (archive) and 5 (pin); nothing
    // is known about "other".
    let floor = |thread: &ThreadId| match thread.to_string().as_str() {
        "fork" => (7, 5),
        _ => (0, 0),
    };

    let raised = sidebar.raise_family_revisions(&floor, false);

    assert_eq!(raised, 1);
    let state = &sidebar.families[0];
    assert_eq!(
        (state.archived, state.archive_revision, state.pin_revision),
        (true, 8, 6),
        "the value is kept; the numbers move above the projection's"
    );
    // A second pass has nothing to raise.
    assert_eq!(sidebar.raise_family_revisions(&floor, false), 0);
}

#[test]
fn a_converted_state_ends_strictly_above_an_equal_projection_but_a_steady_one_is_left_alone() {
    // Given: a family at archive revision 1 / pin revision 1, and a projection holding
    // the same numbers (with another value: the protective side would win there).
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    sidebar.set_family_pinned(&id("root"), true).unwrap();
    sidebar.set_family_archived(&id("root"), true, 10).unwrap();
    let equal = |thread: &ThreadId| {
        if thread == &id("other") {
            (0, 0)
        } else {
            (1, 2)
        }
    };

    // When: a steady state (not just converted) meets an equal projection.
    // Then: nothing changes, so a restart does not renumber.
    assert_eq!(sidebar.raise_family_revisions(&equal, false), 0);
    assert_eq!(sidebar.families[0].archive_revision, 1);

    // When: the same numbers meet a state that was just converted.
    assert_eq!(sidebar.raise_family_revisions(&equal, true), 1);

    // Then: it moves strictly above the projection, and once only.
    let state = &sidebar.families[0];
    assert_eq!((state.archive_revision, state.pin_revision), (2, 3));
    assert_eq!(sidebar.raise_family_revisions(&equal, true), 0);
    // A projection that holds nothing (revision 0 / never synchronised) is no floor.
    assert_eq!(sidebar.raise_family_revisions(&|_| (0, 0), true), 0);
}

#[test]
fn a_family_an_older_host_archived_whole_while_pinned_is_restored_with_its_open_lane() {
    use workspace_state::{LaneLink, LanePolicy};
    // Given: a pinned lead with an attached lane no close has ended, archived together
    // by a host that did not tell pinning and archiving apart
    let dir = TempDir::new().unwrap();
    let mut sidebar = family(&dir);
    sidebar
        .apply_lane_link(
            &id("other"),
            LaneLink {
                lane_id: "lane-1".into(),
                origin_thread_id: id("root"),
                lead_thread_id: Some(id("root")),
                policy: LanePolicy::Attached,
                management_revision: 1,
                detached_since_management_revision: None,
                close_archive: None,
            },
        )
        .unwrap();
    sidebar.set_family_pinned(&id("root"), true).unwrap();
    sidebar.families[0].archived = true;
    sidebar.families[0].archived_at = Some(500);
    sidebar.families[0].archive_revision = 1;

    // When: the state is loaded again
    sidebar.refresh_derived();

    // Then: the whole family, the open lane included, is restored and stays pinned
    // (the pin of a lead protects its open lanes: nothing is archived or deleted)
    let states = sidebar.resolve_effective_states();
    for name in ["root", "fork", "v2", "esc", "other"] {
        let state = state(&states, name);
        assert!(state.pinned && !state.archived, "{name}");
        assert_eq!(state.archived_at, None, "{name}");
    }
    assert!(sidebar.threads.iter().all(|t| t.pinned && !t.archived));
}
