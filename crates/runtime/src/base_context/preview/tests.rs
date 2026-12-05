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
