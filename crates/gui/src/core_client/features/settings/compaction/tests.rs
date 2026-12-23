use workbench_protocol::namespaces::settings::{
    BrowserFeature, FeatureSettingsView, FeatureValues, IdleCompactionFeature, IdleDelayChoice,
    IdleProviderDelay, PullRequestFeature, SettingsRevision, ThreadCleanupFeature,
};

use super::*;

fn view(revision: char, threshold: u32, delay: IdleDelayChoice) -> FeatureSettingsView {
    let values = FeatureValues {
        pull_requests: PullRequestFeature {
            enabled: false,
            auto_fix_enabled: false,
            include_in_review: true,
            pending_poll_seconds: 30,
            stable_poll_seconds: 300,
            timeout_seconds: 30,
        },
        agent_web_tools: true,
        sandbox_escalation: Default::default(),
        browser: BrowserFeature {
            enabled: false,
            executable: None,
            max_pages: 8,
            max_tabs: 4,
            coordinate_actions: false,
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: 0,
            closed_lane_archive_after_days: 1,
            archived_delete_after_days: 0,
        },
        self_improvement: workbench_protocol::namespaces::settings::SelfImprovementFeature {
            enabled: false,
            boundary_learning: false,
            max_candidates: 200,
            daily_limit: 20,
        },
        issue_reporting:
            workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
        idle_compaction: IdleCompactionFeature {
            enabled: true,
            threshold_percent: threshold,
            compaction_enabled: true,
            providers: vec![IdleProviderDelay {
                profile: "api".into(),
                delay,
                models: vec![],
            }],
        },
        web_access: workbench_protocol::namespaces::settings::WebAccessFeature {
            enabled: false,
            port: 7878,
            allowed_hosts: Some(Vec::new()),
            allowed_hosts_count: 0,
            allowed_origins_count: 0,
        },
        run_js: super::super::tests::run_js_saved(false, &["worker:wide", "worker:focused"]),
    };
    FeatureSettingsView {
        revision: SettingsRevision::new(revision.to_string().repeat(64)).unwrap(),
        saved: values.clone(),
        running: values,
        restart_pending: vec![],
        idle_defaults: vec![],
        problem: None,
        web_access: None,
        run_js: super::super::tests::run_js_options(true),
    }
}

// Given: a draft made from one file, and a newer file another client saved
// When: nothing was typed into the draft, and then a value is
// Then: the draft is not an edit until a value is typed, however far the new file is from it
#[test]
fn a_draft_is_edited_only_by_what_was_typed_into_it() {
    let mut draft = CompactionDraft::of(&view('a', 40, IdleDelayChoice::Inherit));
    let elsewhere = view('b', 55, IdleDelayChoice::Minutes(9));
    assert!(!draft.edited());
    assert!(draft.changes(&elsewhere.saved.idle_compaction) > 0);
    draft.threshold = 41;
    assert!(draft.edited());
}
