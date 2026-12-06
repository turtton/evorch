use super::*;
use crate::scratch::ThreadScratch;
use event_bus::EventBus;
use tools::ToolExecutor;

fn runtime(config: &config::Config) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(16));
    AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(crate::compose::UnconfiguredModel),
    )
    .with_model_resolution_and_catalog_cache(
        config,
        None,
        Some(test_support::model_catalog_dir()),
        Arc::new(providers::CodexCatalogCache::default()),
    )
}

fn sandboxed(runtime: &AgentRuntime, root: &Path) {
    *runtime
        .shared
        .sandbox_root
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root.to_path_buf());
}

// Given: a runtime whose model catalog was not loaded
// When: the base context is previewed read-only, then once the lookups were made by a run's start
// Then: the first preview says its window is not known and loads nothing, the second states it
#[tokio::test]
async fn a_read_only_preview_uses_only_the_lookups_already_made() {
    let runtime = runtime(&config::Config::default());
    let before = runtime
        .preview_base_context_read_only(BaseContextRequest::new(Role::Worker))
        .unwrap();
    assert!(!before.window_known);
    let again = runtime
        .preview_base_context_read_only(BaseContextRequest::new(Role::Worker))
        .unwrap();
    assert!(
        !again.window_known,
        "a preview does not resolve for the next one"
    );

    let mut shared = crate::runtime::loop_shared(&Arc::downgrade(&runtime.shared), None).unwrap();
    shared.resolve_compaction().await;
    let after = runtime
        .preview_base_context_read_only(BaseContextRequest::new(Role::Worker))
        .unwrap();
    assert!(after.window_known);
    assert_eq!(after.sections, before.sections);
}

// Given: a runtime with a sandbox root and no thread scratch yet
// When: the base context is previewed read-only
// Then: no scratch is created, the note about it is left out and says why
#[test]
fn a_read_only_preview_does_not_create_the_thread_scratch() {
    let runtime = runtime(&config::Config::default());
    let project = tempfile::tempdir().unwrap();
    sandboxed(&runtime, project.path());
    assert!(runtime.existing_thread_scratch().is_none());

    let report = runtime
        .preview_base_context_read_only(BaseContextRequest {
            project_root: Some(project.path().to_path_buf()),
            thread_id: Some("thread-1".into()),
            ..BaseContextRequest::new(Role::Worker)
        })
        .unwrap();
    assert!(runtime.existing_thread_scratch().is_none());
    assert!(
        report
            .sections
            .iter()
            .all(|section| section.kind != ContextSectionKind::TemporaryFiles)
    );
    assert!(
        report
            .exclusions
            .iter()
            .any(|item| item.item == "Temporary files")
    );
}

// Given: a runtime whose thread scratch exists
// When: a thread's base context is previewed read-only
// Then: the note names the thread's directory, which is not created by the preview
#[test]
fn a_read_only_preview_names_the_thread_directory_without_making_it() {
    let runtime = runtime(&config::Config::default());
    let project = tempfile::tempdir().unwrap();
    let scratch_parent = tempfile::tempdir().unwrap();
    let scratch = Arc::new(ThreadScratch::at(scratch_parent.path().join("scratch")));
    let directory = scratch.thread_dir("thread-1");
    runtime.set_thread_scratch(scratch);
    sandboxed(&runtime, project.path());

    let report = runtime
        .preview_base_context_read_only(BaseContextRequest {
            project_root: Some(project.path().to_path_buf()),
            thread_id: Some("thread-1".into()),
            ..BaseContextRequest::new(Role::Worker)
        })
        .unwrap();
    let note = report
        .sections
        .iter()
        .find(|section| section.kind == ContextSectionKind::TemporaryFiles)
        .expect("the note about the scratch");
    assert!(note.text.contains(&directory.display().to_string()));
    assert!(!directory.exists());
}

fn invalid_skill(root: &Path) {
    let directory = root.join(".agents/evorch/skills/broken");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("SKILL.md"), "no frontmatter at all").unwrap();
}

fn with_skill_source(runtime: AgentRuntime, bus: &Arc<EventBus>) -> AgentRuntime {
    runtime.with_skill_source(Arc::new(crate::skill_source::SkillCatalogSource::new(
        config::Config::default(),
        None,
        Vec::new(),
        Vec::new(),
        Arc::clone(bus),
    )))
}

async fn no_event(events: &mut event_bus::EventReceiver) -> bool {
    tokio::time::timeout(std::time::Duration::from_millis(100), events.recv())
        .await
        .is_err()
}

// Given: two projects that each hold a skill that does not validate, which a run's start
//        reports as a skill diagnostic
// When: both are previewed read-only, in turn and again (a project switch, a section reread)
// Then: no diagnostic is emitted, so none can reach the improvement intake, while a run's own
//       start of the same project does report it
#[tokio::test]
async fn a_read_only_preview_emits_no_skill_diagnostic_when_projects_switch() {
    let bus = Arc::new(EventBus::new(64));
    let runtime = with_skill_source(
        AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus.clone())),
            Arc::new(crate::compose::UnconfiguredModel),
        ),
        &bus,
    );
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let roots = [
        first.path().canonicalize().unwrap(),
        second.path().canonicalize().unwrap(),
    ];
    for root in &roots {
        invalid_skill(root);
        runtime.set_project_trust(root.clone(), crate::rules::ProjectTrust::Approved);
    }
    let mut events = bus.subscribe();
    for root in roots.iter().chain(roots.iter()) {
        runtime
            .preview_base_context_read_only(BaseContextRequest {
                project_root: Some(root.clone()),
                ..BaseContextRequest::new(Role::Worker)
            })
            .unwrap();
    }
    assert!(
        no_event(&mut events).await,
        "a preview published a diagnostic"
    );

    let project = runtime.shared.project(&roots[0]);
    crate::runtime::loop_shared(&Arc::downgrade(&runtime.shared), Some(&project)).unwrap();
    assert!(
        !no_event(&mut events).await,
        "a run's start reports the broken skill"
    );
}

// Given: a runtime whose host composes a project's models on first use, counted here, and has
//        not composed the project at hand
// When: the project is previewed read-only and its skills are listed
// Then: nothing is composed, the preview says the models are not resolved, and the skills are
//       listed; once the host says what it holds, the preview works and still composes nothing
#[test]
fn a_read_only_preview_never_composes_the_models_of_a_project() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let composed = Arc::new(AtomicUsize::new(0));
    let counted = composed.clone();
    let runtime = runtime(&config::Config::default()).with_project_models(Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        None
    }));
    let request = || BaseContextRequest {
        project_root: Some(root.clone()),
        ..BaseContextRequest::new(Role::Worker)
    };

    assert!(!runtime.project_model_resolved(Some(&root)));
    let refused = runtime
        .preview_base_context_read_only(request())
        .unwrap_err();
    assert!(refused.to_string().contains(MODEL_UNRESOLVED), "{refused}");
    let _ = runtime.list_skills_for_host(&root);
    assert_eq!(composed.load(Ordering::SeqCst), 0);

    let runtime = runtime.with_project_model_peek(Arc::new(|_| Some(None)));
    assert!(runtime.project_model_resolved(Some(&root)));
    runtime.preview_base_context_read_only(request()).unwrap();
    assert_eq!(composed.load(Ordering::SeqCst), 0);
    assert!(
        runtime.shared.projects.lock().unwrap().is_empty(),
        "nothing is remembered"
    );
}
