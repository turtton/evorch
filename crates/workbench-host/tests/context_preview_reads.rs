//! The Context Preview reads: the base context of a run shape, described without its text, and
//! the text of one section read apart, masked, bound to the preview it was chosen from. A read
//! creates no run and asks no model.
#[path = "memory_reads/support.rs"]
mod support;

use std::sync::Arc;

use runtime::{AgentRuntime, ProjectTrust, RulesSettings, RulesSource, SkillCatalogSource};
use storage::threads::ThreadUpsert;
use support::{World, operation, ready, world_with_runtime};
use workbench_host::areas::{Areas, diagnostics::DiagnosticsArea};
use workbench_protocol::WorkbenchError;
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::diagnostics::{
    ContextPreview, ContextPreviewSpec, ContextSectionBody, DiagnosticsQuery, DiagnosticsReply,
    GetContextPreview, GetContextSection, MAX_TEXT_BYTES, ReadOutcome,
};
use workbench_protocol::operation::OperationState;
use workbench_protocol::queries::{Query, QueryReply};

/// A host whose runtime has a user rules file and the built-in skills.
struct Fixture {
    world: World,
    /// The credential-shaped text of the user's rules, built here so no source line holds one.
    secret: String,
    _user: tempfile::TempDir,
}

fn fixture() -> Fixture {
    fixture_with(|runtime| runtime)
}

fn fixture_with(more: impl FnOnce(AgentRuntime) -> AgentRuntime) -> Fixture {
    let user = tempfile::tempdir().unwrap();
    let secret = format!("gh{}_{}", "p", "D".repeat(36));
    std::fs::write(
        user.path().join("AGENTS.md"),
        format!("USER-RULE-LINE\nkey {secret}\n"),
    )
    .unwrap();
    let rules = user.path().join("AGENTS.md");
    let user_dir = user.path().to_path_buf();
    let world = world_with_runtime(
        |_| {},
        move |runtime: AgentRuntime| {
            let bus = Arc::new(event_bus::EventBus::new(16));
            let source = SkillCatalogSource::new(
                config::Config::default(),
                Some(user_dir),
                Vec::new(),
                Vec::new(),
                bus,
            );
            more(runtime)
                .with_skill_source(Arc::new(source))
                .with_project_rules(Arc::new(RulesSource::new(
                    ProjectTrust::Approved,
                    RulesSettings::from(&config::RulesConfig::default()),
                    None,
                    None,
                    Some(rules),
                )))
        },
        |parts| Areas {
            diagnostics: DiagnosticsArea::from_parts(
                parts.tasks,
                parts.projection.source("diagnostics").unwrap(),
                parts.database,
                parts.runtime,
                &parts.storage,
                90,
                Default::default(),
            ),
            ..Default::default()
        },
    );
    Fixture {
        world,
        secret,
        _user: user,
    }
}

fn spec(role: &str) -> ContextPreviewSpec {
    ContextPreviewSpec {
        role: role.into(),
        category: None,
        load_skills: Vec::new(),
        conversation: false,
        child: true,
        project: Some(support::project()),
        thread: None,
    }
}

fn ask_preview(
    w: &World,
    id: &str,
    spec: &ContextPreviewSpec,
) -> Result<ReadOutcome<ContextPreview>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetContextPreview(
        GetContextPreview {
            operation_id: operation(id),
            spec: spec.clone(),
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::ContextPreview(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn preview(w: &World, id: &str, spec: &ContextPreviewSpec) -> ContextPreview {
    let outcome = w.read(|| ask_preview(w, id, spec));
    assert!(ready(&outcome.operation.state), "{:?}", outcome.operation);
    let preview = outcome.data.expect("the preview is read");
    preview.validate().unwrap();
    preview
}

fn failed(w: &World, id: &str, spec: &ContextPreviewSpec) -> ErrorCode {
    let outcome = w.read(|| ask_preview(w, id, spec));
    assert!(outcome.data.is_none(), "{outcome:?}");
    match outcome.operation.state {
        OperationState::Failed { code } => code,
        other => panic!("{other:?}"),
    }
}

fn ask_section(
    w: &World,
    id: &str,
    spec: &ContextPreviewSpec,
    snapshot_ref: &str,
    index: u32,
) -> Result<ReadOutcome<ContextSectionBody>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetContextSection(
        GetContextSection {
            operation_id: operation(id),
            spec: spec.clone(),
            snapshot_ref: snapshot_ref.into(),
            index,
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::ContextSection(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn section_text(
    w: &World,
    id: &str,
    spec: &ContextPreviewSpec,
    snapshot_ref: &str,
    index: u32,
) -> ContextSectionBody {
    let body = w
        .read(|| ask_section(w, id, spec, snapshot_ref, index))
        .data
        .expect("the section is read");
    body.validate().unwrap();
    body
}

fn section_failure(
    w: &World,
    id: &str,
    spec: &ContextPreviewSpec,
    snapshot_ref: &str,
    index: u32,
) -> ErrorCode {
    let outcome = w.read(|| ask_section(w, id, spec, snapshot_ref, index));
    assert!(outcome.data.is_none(), "{outcome:?}");
    match outcome.operation.state {
        OperationState::Failed { code } => code,
        other => panic!("{other:?}"),
    }
}

fn index_of(preview: &ContextPreview, kind: &str) -> u32 {
    preview
        .sections
        .iter()
        .find(|section| section.kind == kind)
        .unwrap_or_else(|| panic!("no {kind} section in {:?}", preview.sections))
        .index
}

// Given: a worker run shape / When: its preview is read
// Then: sections, tools and what is left out are listed with sizes and sources, and the reply
//       carries no section text; the model is the one routing resolves
#[test]
fn a_preview_lists_sections_tools_and_exclusions_without_any_text() {
    let f = fixture();
    let preview = preview(&f.world, "p", &spec("worker"));
    assert!(!preview.sections.is_empty() && !preview.tools.is_empty());
    let rules = preview
        .sections
        .iter()
        .find(|section| section.kind == "Rules")
        .expect("the user's rules");
    assert!(rules.source.starts_with("Files "), "{}", rules.source);
    assert!(rules.tokens > 0 && rules.in_system_message);
    assert!(!rules.digest.is_empty());
    assert!(
        preview
            .excluded_tools
            .iter()
            .any(|note| note.item == "delegate"),
        "a delegated worker cannot delegate: {:?}",
        preview.excluded_tools
    );
    assert!(
        preview
            .exclusions
            .iter()
            .any(|note| note.item == "Task prompt"),
        "{:?}",
        preview.exclusions
    );
    let wire = serde_json::to_string(&preview).unwrap();
    assert!(!wire.contains("USER-RULE-LINE"), "{wire}");
    assert!(preview.selected_model.contains("test"));
}

// Given: a rules file holding a credential-shaped string
// When: the Rules section is read / Then: its text is masked, the rest is there, and the preview
//       reply never held either
#[test]
fn a_section_is_read_apart_and_masked() {
    let f = fixture();
    let s = spec("worker");
    let preview = preview(&f.world, "p", &s);
    let rules = index_of(&preview, "Rules");
    let body = section_text(&f.world, "s", &s, &preview.snapshot_ref, rules);
    assert_eq!(body.index, rules);
    assert!(body.text.text.contains("USER-RULE-LINE"), "{:?}", body.text);
    assert!(!body.text.text.contains(&f.secret), "{:?}", body.text);
    assert!(!body.text.text.contains(&"D".repeat(20)), "{:?}", body.text);
    assert!(!body.text.truncated && body.text.text.len() <= MAX_TEXT_BYTES);
    assert!(!serde_json::to_string(&preview).unwrap().contains(&f.secret));
}

// Given: a preview and its reference
// When: a section is asked for with another reference, a spec that previews something else, or an
//       index past the end
// Then: it is refused (`Conflict`, `Conflict`, `InvalidRequest`), never another section's text
#[test]
fn a_section_is_bound_to_the_preview_it_was_chosen_from() {
    let f = fixture();
    let s = spec("worker");
    let preview = preview(&f.world, "p", &s);
    let stale = "0".repeat(64);
    assert_eq!(
        section_failure(&f.world, "stale", &s, &stale, 0),
        ErrorCode::Conflict
    );
    let other = ContextPreviewSpec {
        child: false,
        ..s.clone()
    };
    assert_eq!(
        section_failure(&f.world, "other", &other, &preview.snapshot_ref, 0),
        ErrorCode::Conflict
    );
    let past = u32::try_from(preview.sections.len()).unwrap();
    assert_eq!(
        section_failure(&f.world, "past", &s, &preview.snapshot_ref, past),
        ErrorCode::InvalidRequest
    );
}

// Given: the same spec read twice and two specs that differ in one choice
// Then: the same spec gives the same reference and sections, a different choice changes the
//       reference and exactly the digests of what it changes
#[test]
fn the_same_spec_previews_the_same_and_a_choice_changes_what_it_changes() {
    let f = fixture();
    let s = spec("worker");
    let first = preview(&f.world, "a", &s);
    let again = preview(&f.world, "b", &s);
    assert_eq!(first, again);

    let planner = preview(&f.world, "c", &spec("planner"));
    assert_ne!(first.snapshot_ref, planner.snapshot_ref);
    let rules = |p: &ContextPreview| {
        p.sections
            .iter()
            .find(|section| section.kind == "Rules")
            .map(|section| section.digest.clone())
    };
    assert_eq!(
        rules(&first),
        rules(&planner),
        "the rules do not depend on the role"
    );
    let baseline = |p: &ContextPreview| {
        p.sections
            .iter()
            .find(|section| section.kind == "Role baseline")
            .map(|section| section.digest.clone())
    };
    assert_ne!(baseline(&first), baseline(&planner));

    let with_skill = preview(
        &f.world,
        "d",
        &ContextPreviewSpec {
            load_skills: vec!["git-best-practices".into()],
            ..s
        },
    );
    assert!(
        with_skill
            .sections
            .iter()
            .any(|section| section.kind == "Skills")
    );
    assert!(
        first
            .sections
            .iter()
            .all(|section| section.kind != "Skills")
    );
}

// Given: a role that has no base context, an unknown skill, an unknown category and an unknown project
// Then: each is refused and the others still read
#[test]
fn what_cannot_be_composed_is_refused() {
    let f = fixture();
    assert_eq!(
        failed(&f.world, "role", &spec("compactor")),
        ErrorCode::InvalidRequest
    );

    let unknown_skill = ContextPreviewSpec {
        load_skills: vec!["no-such-skill".into()],
        ..spec("worker")
    };
    assert_eq!(
        failed(&f.world, "skill", &unknown_skill),
        ErrorCode::InvalidRequest
    );

    let unknown_category = ContextPreviewSpec {
        category: Some("no-such-category".into()),
        ..spec("worker")
    };
    assert_eq!(
        failed(&f.world, "category", &unknown_category),
        ErrorCode::InvalidRequest
    );

    let unknown = ask_preview(
        &f.world,
        "project",
        &ContextPreviewSpec {
            project: Some(ProjectId::new("project-unknown").unwrap()),
            ..spec("worker")
        },
    )
    .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);

    preview(&f.world, "fine", &spec("worker"));
}

// Given: a thread of this project and one of another directory
// When: previews name them / Then: the first reads, the second does not belong, an unknown one is
//       not found, and a thread without its project is refused as malformed
#[test]
fn a_thread_must_be_known_and_live_in_the_previewed_project() {
    let f = fixture();
    let handle = f.world.store.handle();
    let root = f.world.dir.path().canonicalize().unwrap();
    for (id, project_root) in [
        ("mine", root.display().to_string()),
        ("theirs", "/somewhere/else".to_owned()),
    ] {
        handle
            .upsert_thread_runtime(&ThreadUpsert {
                thread_id: id.into(),
                project_root: Some(project_root),
                ..Default::default()
            })
            .unwrap();
    }
    let named = |thread: &str| ContextPreviewSpec {
        thread: Some(ThreadId::new(thread).unwrap()),
        ..spec("worker")
    };
    preview(&f.world, "mine", &named("mine"));
    assert_eq!(
        failed(&f.world, "theirs", &named("theirs")),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        failed(&f.world, "missing", &named("missing")),
        ErrorCode::NotFound
    );
    let mut orphan = named("mine");
    orphan.project = None;
    assert!(orphan.validate().is_err());
}

// Given: a Worker, a Planner and a child Worker, each started as a conversation or not
// When: their previews are read
// Then: only a Worker that starts a conversation carries the `conversation` category the
//       composer gives it, whichever way the spec leaves the category, and its text differs
#[test]
fn a_worker_conversation_is_previewed_with_the_conversation_category() {
    let f = fixture();
    let root = ContextPreviewSpec {
        conversation: true,
        child: false,
        ..spec("worker")
    };
    let conversation = preview(&f.world, "root", &root);
    assert_eq!(conversation.category.as_deref(), Some("conversation"));

    let planner = ContextPreviewSpec {
        role: "planner".into(),
        ..root.clone()
    };
    assert_eq!(preview(&f.world, "planner", &planner).category, None);
    let child = ContextPreviewSpec {
        child: true,
        ..root.clone()
    };
    assert_eq!(preview(&f.world, "child", &child).category, None);
    let plain = ContextPreviewSpec {
        conversation: false,
        ..root.clone()
    };
    let plain = preview(&f.world, "plain", &plain);
    assert_eq!(plain.category, None);
    assert_ne!(plain.snapshot_ref, conversation.snapshot_ref);
    assert!(conversation.sections.len() > plain.sections.len());
}

// Given: a host that composes a project's models on first use (counted) and has not done so
// When: the project is previewed
// Then: the preview is refused as unresolved and the host composed nothing
#[test]
fn a_preview_does_not_compose_the_models_of_a_project() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let composed = Arc::new(AtomicUsize::new(0));
    let counted = composed.clone();
    let f = fixture_with(move |runtime| {
        runtime.with_project_models(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            None
        }))
    });
    assert_eq!(
        failed(&f.world, "cold", &spec("worker")),
        ErrorCode::InvalidRequest
    );
    assert_eq!(composed.load(Ordering::SeqCst), 0);
}
