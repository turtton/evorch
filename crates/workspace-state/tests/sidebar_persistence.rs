use tempfile::{TempDir, tempdir};
use workspace_state::{
    AllowedDirectory, ProjectError, ProjectId, ProjectRecord, SidebarError, SidebarState, ThreadId,
    ThreadRecord, TrustState, load_sidebar, save_sidebar, sidebar_from_json, sidebar_to_json,
};

fn valid_sidebar() -> (TempDir, SidebarState) {
    let directory = tempdir().expect("temporary directory must be created");
    let root = directory.path().join("project");
    std::fs::create_dir(&root).expect("project directory must be created");
    let mut sidebar = SidebarState::default();
    let project_id = ProjectId::new("p1");
    sidebar
        .add_project(project_id.clone(), "One", &root)
        .expect("project must be added");
    sidebar
        .create_thread(ThreadId::new("t1"), project_id, "Thread")
        .expect("thread must be added");
    (directory, sidebar)
}

#[test]
fn sidebar_json_roundtrip() {
    // Given: a valid sidebar and an isolated persistence path.
    let (_project, sidebar) = valid_sidebar();
    let directory = tempdir().expect("temporary directory must be created");
    let path = directory.path().join("sidebar.json");

    // When: both JSON and file persistence surfaces round-trip it.
    let json = sidebar_to_json(&sidebar).expect("sidebar must serialize");
    let memory = sidebar_from_json(&json).expect("sidebar must deserialize");
    save_sidebar(&sidebar, &path).expect("sidebar must save");
    let file = load_sidebar(&path).expect("sidebar must load");

    // Then: both restore the complete model.
    assert_eq!(memory, sidebar);
    assert_eq!(file, sidebar);
}

#[test]
fn load_rejects_unknown_project_ref_duplicate_thread_and_relative_trust_path() {
    // Given: independently malformed sidebar states.
    let (_project, valid) = valid_sidebar();
    let mut unknown = valid.clone();
    unknown.threads[0].project_id = ProjectId::new("missing");
    let mut duplicate = valid.clone();
    duplicate.threads.push(duplicate.threads[0].clone());
    let mut relative = valid;
    relative.projects[0]
        .allowed_directories
        .push(AllowedDirectory {
            path: "relative".into(),
            trust: TrustState::Approved,
        });

    // When: malformed JSON crosses the public load boundary.
    let results = [unknown, duplicate, relative].map(|state| {
        let json = serde_json::to_string(&state).expect("fixture must serialize");
        sidebar_from_json(&json)
    });

    // Then: referential and path trust violations remain typed.
    assert!(matches!(&results[0], Err(SidebarError::Validation(_))));
    assert!(matches!(&results[1], Err(SidebarError::Validation(_))));
    assert_eq!(
        results[2],
        Err(SidebarError::Project(ProjectError::NotAbsolute))
    );
}

#[test]
fn load_keeps_allowed_directories_that_no_longer_exist() {
    // Given: a saved approved directory that was deleted, and one stored inside the project.
    let (_project, mut sidebar) = valid_sidebar();
    let directory = tempdir().expect("temporary directory must be created");
    let gone = directory
        .path()
        .canonicalize()
        .expect("temporary directory canonicalizes")
        .join("deleted-checkout");
    sidebar.projects[0]
        .allowed_directories
        .push(AllowedDirectory {
            path: gone.clone(),
            trust: TrustState::Approved,
        });
    let json = serde_json::to_string(&sidebar).expect("fixture must serialize");
    let mut inside = sidebar.clone();
    inside.projects[0].allowed_directories[0].path = inside.projects[0].repo_root.join("gone");
    let inside = serde_json::to_string(&inside).expect("fixture must serialize");

    // When: both cross the public load boundary.
    let loaded = sidebar_from_json(&json).expect("a missing directory must not block loading");
    let nested = sidebar_from_json(&inside);

    // Then: the record and its trust are kept, and placement rules still hold lexically.
    assert_eq!(
        loaded.projects[0].allowed_directories,
        [AllowedDirectory {
            path: gone,
            trust: TrustState::Approved,
        }]
    );
    assert_eq!(
        nested,
        Err(SidebarError::Project(ProjectError::NestedInProjectRoot))
    );
}

#[test]
fn load_rejects_noncanonical_allowed_directory() {
    // Given: persisted state whose allowed path resolves through a parent component.
    let (_project, mut sidebar) = valid_sidebar();
    let directory = tempdir().expect("temporary directory must be created");
    let allowed = directory.path().join("allowed");
    std::fs::create_dir(&allowed).expect("allowed directory must be created");
    sidebar.projects[0]
        .allowed_directories
        .push(AllowedDirectory {
            path: allowed.join("..").join("allowed"),
            trust: TrustState::Approved,
        });
    let json = serde_json::to_string(&sidebar).expect("fixture must serialize");

    // When: tampered JSON crosses the public load boundary.
    let result = sidebar_from_json(&json);

    // Then: canonical identity is required rather than silently normalizing persisted trust.
    assert_eq!(
        result,
        Err(SidebarError::Project(ProjectError::NotCanonical))
    );
}

#[test]
fn load_rejects_allowed_directory_inside_project_root() {
    // Given: persisted state that stores a project-root descendant as an explicit allowed directory.
    let (_project, mut sidebar) = valid_sidebar();
    let nested = sidebar.projects[0].repo_root.join("nested");
    std::fs::create_dir_all(&nested).expect("nested directory must be created");
    sidebar.projects[0]
        .allowed_directories
        .push(AllowedDirectory {
            path: nested,
            trust: TrustState::Approved,
        });
    let json = serde_json::to_string(&sidebar).expect("fixture must serialize");

    // When: tampered JSON crosses the public load boundary.
    let result = sidebar_from_json(&json);

    // Then: project-root descendants are never stored as separate allowed directories.
    assert_eq!(
        result,
        Err(SidebarError::Project(ProjectError::NestedInProjectRoot))
    );
}

#[test]
fn load_rejects_nested_allowed_directories() {
    // Given: persisted state with one allowed directory contained by another.
    let (_project, mut sidebar) = valid_sidebar();
    let directory = tempdir().expect("temporary directory must be created");
    let parent = directory.path().join("allowed");
    let child = parent.join("nested");
    std::fs::create_dir_all(&child).expect("allowed directories must be created");
    sidebar.projects[0].allowed_directories = vec![
        AllowedDirectory {
            path: parent,
            trust: TrustState::Approved,
        },
        AllowedDirectory {
            path: child,
            trust: TrustState::Unapproved,
        },
    ];
    let json = serde_json::to_string(&sidebar).expect("fixture must serialize");

    // When: tampered JSON crosses the public load boundary.
    let result = sidebar_from_json(&json);

    // Then: overlapping trust roots are rejected fail-closed.
    assert_eq!(
        result,
        Err(SidebarError::Project(ProjectError::NestedInExistingAllowed))
    );
}

#[test]
fn load_accepts_canonical_external_allowed_directory() {
    // Given: persisted state with one canonical directory outside the project root.
    let (_project, mut sidebar) = valid_sidebar();
    let directory = tempdir().expect("temporary directory must be created");
    let allowed = directory.path().join("allowed");
    std::fs::create_dir(&allowed).expect("allowed directory must be created");
    let canonical = allowed.canonicalize().expect("allowed path canonicalizes");
    sidebar.projects[0]
        .allowed_directories
        .push(AllowedDirectory {
            path: canonical.clone(),
            trust: TrustState::Approved,
        });
    let json = serde_json::to_string(&sidebar).expect("fixture must serialize");

    // When: valid JSON crosses the public load boundary.
    let loaded = sidebar_from_json(&json).expect("valid sidebar must load");

    // Then: the external trust path and state are preserved.
    assert_eq!(loaded.projects[0].allowed_directories[0].path, canonical);
    assert_eq!(
        loaded.projects[0].allowed_directories[0].trust,
        TrustState::Approved
    );
}

#[test]
fn sidebar_fixture_types_are_public_and_serializable() {
    // Given: public project and thread record constructors used by future UI adapters.
    let project = ProjectRecord {
        id: ProjectId::new("p1"),
        name: "One".to_owned(),
        repo_root: "/tmp/project".into(),
        allowed_directories: Vec::new(),
        trust: TrustState::Unapproved,
        next_thread_sandbox_review: None,
    };
    let thread = ThreadRecord::new(ThreadId::new("t1"), project.id.clone(), "Thread");

    // When: records are embedded without renderer/runtime types.
    let state = SidebarState {
        projects: vec![project],
        threads: vec![thread],
        ..SidebarState::default()
    };

    // When: the fixture shape crosses serde's JSON boundary.
    let json = serde_json::to_string(&state).expect("fixture must serialize");
    let restored: SidebarState = serde_json::from_str(&json).expect("fixture must deserialize");

    // Then: project and thread identity, association, and display fields survive.
    assert_eq!(restored, state);
}

// Projects saved before trust existed load untrusted until the operator approves them.
#[test]
fn projects_saved_without_trust_load_untrusted() {
    let root = tempfile::tempdir().expect("project root");
    let root = root.path().canonicalize().expect("canonical root");
    let json = serde_json::json!({
        "version": 1,
        "projects": [{"id": "p1", "name": "One", "repo_root": root, "allowed_directories": []}],
        "selected_project": null,
        "threads": [],
        "active_thread": null,
    });

    let sidebar = workspace_state::sidebar_from_json(&json.to_string()).expect("legacy sidebar");

    assert_eq!(sidebar.projects[0].trust, TrustState::Unapproved);
}

#[test]
fn sidebar_saved_before_thread_review_settings_loads_without_them() {
    // Given: a project and a thread written before either carried a review setting.
    let (_project, sidebar) = valid_sidebar();
    let mut json: serde_json::Value =
        serde_json::from_str(&sidebar_to_json(&sidebar).unwrap()).unwrap();
    assert!(
        json["projects"][0]
            .get("next_thread_sandbox_review")
            .is_none()
    );
    assert!(json["threads"][0].get("sandbox_review").is_none());

    // When: it is loaded.
    json["version"] = serde_json::json!(workspace_state::SIDEBAR_SCHEMA_VERSION);
    let loaded = sidebar_from_json(&json.to_string()).expect("an old sidebar must still load");

    // Then: no thread has its own setting and no project has a next-thread default.
    assert_eq!(loaded.threads[0].sandbox_review, None);
    assert_eq!(loaded.projects[0].next_thread_sandbox_review, None);
}

#[test]
fn thread_and_project_review_settings_survive_a_round_trip() {
    use workspace_state::{ReviewMode, ReviewOrigin, ReviewValue, ThreadReview};
    // Given: a pinned thread (copied from a default) and a project default.
    let (_project, mut sidebar) = valid_sidebar();
    let value = ReviewValue {
        mode: ReviewMode::Yolo,
        escalate_to_user_on_deny: true,
    };
    sidebar.threads[0].sandbox_review = Some(ThreadReview {
        value,
        origin: ReviewOrigin::Inherited,
    });
    sidebar.projects[0].next_thread_sandbox_review = Some(value);

    // When: it is saved and loaded.
    let restored = sidebar_from_json(&sidebar_to_json(&sidebar).unwrap()).unwrap();

    // Then: the value and where it came from are both kept.
    assert_eq!(
        restored.threads[0].sandbox_review,
        sidebar.threads[0].sandbox_review
    );
    assert_eq!(restored.projects[0].next_thread_sandbox_review, Some(value));
}
