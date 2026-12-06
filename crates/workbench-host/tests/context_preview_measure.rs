//! Manual host-side performance harness for the Context tab's Preview. Never asserts on
//! wall-clock time. Run with `cargo test --release --offline -p workbench-host --test
//! context_preview_measure -- --ignored --nocapture`. Only synthetic TempDir data is used: a user
//! rules file of `CONTEXT_PREVIEW_MEASURE_RULES_KIB` KiB (default 256) and the built-in skills.
//!
//! One run prints one line, `RESULT rules_kib=.. preview_ms=.. section_ms=.. compare_ms=..`: a
//! preview, the text of its largest section (masked and cut to the reply bound) and the two
//! previews of Compare. A read is the whole `ask, wait for the counted task, ask again` of a
//! client, and each is read once before it is timed.
#[path = "memory_reads/support.rs"]
mod support;

use std::sync::Arc;
use std::time::Instant;

use runtime::{ProjectTrust, RulesSettings, RulesSource, SkillCatalogSource};
use support::{World, operation, world_with_runtime};
use workbench_host::areas::{Areas, diagnostics::DiagnosticsArea};
use workbench_protocol::namespaces::diagnostics::{
    ContextPreview, ContextPreviewSpec, DiagnosticsQuery, DiagnosticsReply, GetContextPreview,
    GetContextSection,
};
use workbench_protocol::queries::{Query, QueryReply};

fn ms(at: Instant) -> f64 {
    at.elapsed().as_secs_f64() * 1000.0
}

fn spec(role: &str) -> ContextPreviewSpec {
    ContextPreviewSpec {
        role: role.into(),
        category: None,
        load_skills: Vec::new(),
        conversation: true,
        child: false,
        project: Some(support::project()),
        thread: None,
    }
}

fn preview(w: &World, id: &str, spec: &ContextPreviewSpec) -> ContextPreview {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetContextPreview(
            GetContextPreview {
                operation_id: operation(id),
                spec: spec.clone(),
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::ContextPreview(outcome)) => {
            outcome.data.expect("the preview is read")
        }
        other => panic!("{other:?}"),
    }
}

fn section(w: &World, id: &str, spec: &ContextPreviewSpec, preview: &ContextPreview, index: u32) {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetContextSection(
            GetContextSection {
                operation_id: operation(id),
                spec: spec.clone(),
                snapshot_ref: preview.snapshot_ref.clone(),
                index,
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::ContextSection(outcome)) => {
            outcome.data.expect("the section is read");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
#[ignore = "manual performance measurement"]
fn measure_context_preview_reads() {
    let kib: usize = std::env::var("CONTEXT_PREVIEW_MEASURE_RULES_KIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(256);
    let user = tempfile::tempdir().unwrap();
    let rules = user.path().join("AGENTS.md");
    let line = "Always write the test first and keep the change small. 日本語の規則。\n";
    std::fs::write(&rules, line.repeat(kib * 1024 / line.len())).unwrap();
    let user_dir = user.path().to_path_buf();
    let rules_path = rules.clone();
    let w = world_with_runtime(
        |_| {},
        move |runtime| {
            let bus = Arc::new(event_bus::EventBus::new(16));
            let source = SkillCatalogSource::new(
                config::Config::default(),
                Some(user_dir),
                Vec::new(),
                Vec::new(),
                bus,
            );
            runtime
                .with_skill_source(Arc::new(source))
                .with_project_rules(Arc::new(RulesSource::new(
                    ProjectTrust::Approved,
                    RulesSettings::from(&config::RulesConfig::default()),
                    None,
                    None,
                    Some(rules_path),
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
    let worker = spec("worker");
    let planner = spec("planner");
    let warm = preview(&w, "warm", &worker);
    let largest = warm
        .sections
        .iter()
        .max_by_key(|section| section.tokens)
        .expect("a section")
        .index;
    section(&w, "warm-section", &worker, &warm, largest);
    preview(&w, "warm-planner", &planner);

    let at = Instant::now();
    let read = preview(&w, "preview", &worker);
    let preview_ms = ms(at);
    let at = Instant::now();
    section(&w, "section", &worker, &read, largest);
    let section_ms = ms(at);
    let at = Instant::now();
    preview(&w, "compare-a", &worker);
    preview(&w, "compare-b", &planner);
    let compare_ms = ms(at);
    println!(
        "RESULT rules_kib={kib} preview_ms={preview_ms:.1} section_ms={section_ms:.1} compare_ms={compare_ms:.1}"
    );
}
