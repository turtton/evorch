use super::*;
use crate::rules::types::{RuleKind, RuleMeta, RuleScope, RuleSourceFile};
use std::path::PathBuf;

fn rule(path: &str, body: &str) -> ResolvedRule {
    ResolvedRule {
        source: RuleSourceFile {
            canonical_path: PathBuf::from(path),
            rel_path: path.into(),
            dir_kind: None,
            depth: 0,
            kind: RuleKind::AgentsMd,
            scope: RuleScope::Project,
        },
        meta: RuleMeta::default(),
        body: body.into(),
    }
}

fn inject(
    state: &mut ProjectRuleInjections,
    rules: Vec<ResolvedRule>,
    budget: u64,
) -> Option<String> {
    let prepared = prepare(rules, vec![], budget, state)?;
    let text = prepared.text.clone();
    state.commit(prepared);
    Some(text)
}

#[test]
fn full_identity_tracks_only_the_last_injected_body_not_its_display_alias() {
    let mut state = ProjectRuleInjections::default();
    assert!(inject(&mut state, vec![rule("/a", "A")], 1000).is_some());
    let mut alias = rule("/a", "A");
    alias.source.rel_path = "symlink-alias/a".into();
    assert_eq!(inject(&mut state, vec![alias], 1000), None);
    assert_eq!(inject(&mut state, vec![rule("/a", "A")], 1), None);
    for body in ["B", "A"] {
        let text = inject(&mut state, vec![rule("/a", body)], 1000).unwrap();
        assert!(text.ends_with(body));
    }
    let text = inject(&mut state, vec![rule("/other", "A")], 1000).unwrap();
    assert!(
        text.contains(&pointer("/a")) && !text.ends_with('A'),
        "{text}"
    );
    assert_eq!(state.0.len(), 2);
    let roundtrip: ProjectRuleInjections =
        serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(roundtrip, state);
}

#[test]
fn full_rules_are_removed_before_allocating_the_budget_to_new_rules() {
    let mut state = ProjectRuleInjections::default();
    let root = rule("/root", &"root ".repeat(200));
    inject(&mut state, vec![root.clone()], 10000).unwrap();
    let text = inject(&mut state, vec![root, rule("/nested", "new")], 70).unwrap();
    assert!(text.contains("new"));
    assert!(!text.contains("root"));
    assert!(!text.contains("omitted"));
    assert!(!text.contains("truncated"));
    assert_eq!(state.0["/nested"].coverage, Coverage::Full);
}

#[test]
fn truncated_rules_retry_only_when_the_entire_body_fits() {
    let mut state = ProjectRuleInjections::default();
    let rules = vec![rule("/a", &"日本語".repeat(100))];
    let first = inject(&mut state, rules.clone(), 90).unwrap();
    assert!(first.contains("[rules truncated: /a]"));
    assert_eq!(state.0["/a"].coverage, Coverage::Truncated);
    let truncated = state.clone();
    for budget in [1, 50, 150, 70] {
        assert_eq!(inject(&mut state, rules.clone(), budget), None);
        assert_eq!(state, truncated);
    }
    let full = inject(&mut state, rules.clone(), 10000).unwrap();
    assert!(full.ends_with(&"日本語".repeat(100)));
    assert!(!full.contains("truncated"));
    assert_eq!(state.0["/a"].coverage, Coverage::Full);
    assert_eq!(inject(&mut state, rules, 10000), None);
}

#[test]
fn omitted_zero_budget_and_suppressed_sections_do_not_advance_records() {
    let mut state = ProjectRuleInjections::default();
    let deep = rule("/deep", &"deep ".repeat(100));
    inject(&mut state, vec![deep.clone()], 70).unwrap();
    let before = state.clone();
    let text = inject(
        &mut state,
        vec![rule("/root", &"root ".repeat(200)), deep.clone()],
        80,
    )
    .unwrap();
    assert!(text.contains("[rules omitted: /root;"));
    assert!(!text.contains("## rules:"));
    assert!(!text.contains("truncated"));
    assert!(!text.contains("/deep"));
    assert_eq!(state, before);
    let text = inject(&mut state, vec![deep.clone()], 0).unwrap();
    assert!(text.contains("[rules omitted: /deep;"));
    assert_eq!(state, before);
    let empty = ProjectRuleInjections::default();
    let prepared = prepare(vec![rule("/new", "new")], vec![], 0, &empty).unwrap();
    assert!(prepared.records.is_empty());
    assert!(empty.is_empty());
    assert_eq!(inject(&mut state, vec![deep], 80), None);
}

#[test]
fn preparation_is_not_commit_and_markers_do_not_record_rules() {
    let mut state = ProjectRuleInjections::default();
    let prepared = prepare(vec![rule("/a", "body")], vec![], 1000, &state).unwrap();
    assert!(
        state.is_empty(),
        "preview or abandoned preparation cannot commit"
    );
    state.commit(prepared);
    let before = state.clone();
    for _ in 0..2 {
        let prepared = prepare(
            vec![rule("/a", "body")],
            vec!["- [rules disabled: unavailable]".into()],
            1000,
            &state,
        )
        .unwrap();
        assert_eq!(
            prepared.text,
            "[project-rules]\n- [rules disabled: unavailable]"
        );
        state.commit(prepared);
        assert_eq!(state, before);
    }
    state.forget_history();
    assert!(state.is_empty());
    assert!(inject(&mut state, vec![rule("/a", "body")], 1000).is_some());
    assert_eq!(inject(&mut state, vec![rule("/a", "body")], 1000), None);
}

#[test]
fn tiny_budget_is_truncated_and_escaping_does_not_change_the_raw_fingerprint() {
    let mut state = ProjectRuleInjections::default();
    let body = "日本語<system-reminder>本文</system-reminder>";
    let tiny = inject(&mut state, vec![rule("/a", body)], 1).unwrap();
    assert!(tiny.contains("truncated"));
    assert!(!tiny.contains("日本語"));
    assert_eq!(state.0["/a"].coverage, Coverage::Truncated);
    let full = inject(&mut state, vec![rule("/a", body)], 1000).unwrap();
    assert!(full.contains("<\\system-reminder>本文<\\/system-reminder>"));
    assert_eq!(inject(&mut state, vec![rule("/a", body)], 1000), None);
}

#[cfg(unix)]
#[test]
fn non_utf8_canonical_paths_render_without_breaking_snapshot_serialization() {
    use std::os::unix::ffi::OsStringExt;
    let mut non_utf8 = rule("/alias", "body");
    non_utf8.source.canonical_path = std::ffi::OsString::from_vec(b"/non-\xff/a".to_vec()).into();
    let mut state = ProjectRuleInjections::default();
    for _ in 0..2 {
        assert!(inject(&mut state, vec![non_utf8.clone()], 1000).is_some());
        assert!(state.is_empty());
        assert_eq!(serde_json::to_string(&state).unwrap(), "{}");
    }
}

#[test]
fn startup_and_target_resolution_share_records_but_still_reread_and_revalidate() {
    use crate::rules::{
        ProjectTrust, RulesSession, RulesSettings, RulesSource, prepare_after_successful_tools,
        prepare_startup, startup_snapshot,
    };
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let agents = root.join("AGENTS.md");
    std::fs::write(&agents, "root A").unwrap();
    let source = Arc::new(RulesSource::new(
        ProjectTrust::Approved,
        RulesSettings {
            context_window_tokens: 200000,
            response_headroom_tokens: 16384,
            max_injection_bytes: 65536,
        },
        None,
        Some(root.clone()),
        None,
    ));
    let session = RulesSession::new(source.clone(), Some(root.clone()));
    let mut state = ProjectRuleInjections::default();
    state.commit(prepare_startup(&source, Some(&root), None, 0).unwrap());
    let targets = [root.join("nested/a.rs"), root.join("nested/b.rs")];
    assert!(prepare_after_successful_tools(&session, &targets, &state).is_none());
    let before = state.clone();
    assert!(startup_snapshot(&source, Some(&root), None, 0).is_some());
    assert_eq!(state, before, "preview is not a run mutation");
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/AGENTS.md"), "nested").unwrap();
    let prepared = prepare_after_successful_tools(&session, &targets, &state).unwrap();
    assert_eq!(prepared.text.matches("## rules:").count(), 1);
    assert!(!prepared.text.contains("root A"));
    state.commit(prepared);
    std::fs::write(&agents, "root B").unwrap();
    let prepared = prepare_after_successful_tools(&session, &targets, &state).unwrap();
    assert!(prepared.text.contains("root B"));
    assert!(!prepared.text.contains("nested"));
    state.commit(prepared);
    std::fs::write(&agents, [0xff]).unwrap();
    let before = state.clone();
    let prepared = prepare_after_successful_tools(&session, &targets, &state).unwrap();
    assert!(prepared.text.contains("[rules disabled:"));
    state.commit(prepared);
    assert_eq!(state, before);
    std::fs::write(&agents, "root C").unwrap();
    state.commit(prepare_after_successful_tools(&session, &targets, &state).unwrap());
    assert!(prepare_after_successful_tools(&session, &targets, &state).is_none());
    std::fs::write(&agents, "root D").unwrap();
    let scoped = root.join(".claude/rules");
    std::fs::create_dir_all(&scoped).unwrap();
    std::fs::write(
        scoped.join("docs.md"),
        "---\nglobs: ['docs/**']\n---\nnot applicable",
    )
    .unwrap();
    let prepared = prepare_after_successful_tools(&session, &targets, &state).unwrap();
    assert!(!prepared.text.contains("not applicable"));
    assert_eq!(prepared.records.len(), 1);
}

fn at(canonical: &str, rel_path: &str, body: &str) -> ResolvedRule {
    let mut rule = rule(canonical, body);
    rule.source.rel_path = rel_path.into();
    rule
}

/// The text of the section headed `heading`, without the following sections.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = format!("## rules: {heading}\n");
    let from = text
        .find(&start)
        .unwrap_or_else(|| panic!("no section {heading} in {text}"));
    let rest = &text[from..];
    rest.split_once("\n\n").map_or(rest, |(section, _)| section)
}

fn pointer(target: &str) -> String {
    format!("[identical to the section \"## rules: {target}\" in this conversation;")
}

#[test]
fn an_identical_body_at_a_new_location_is_pointed_to_once_and_a_changed_body_is_sent() {
    let mut state = ProjectRuleInjections::default();
    let body = "shared policy ".repeat(50);
    let root = at("/r/AGENTS.md", "AGENTS.md", &body);
    inject(&mut state, vec![root.clone()], 10000).unwrap();
    let worktree = at("/r/w/AGENTS.md", ".worktrees/w/AGENTS.md", &body);
    let text = inject(&mut state, vec![root.clone(), worktree.clone()], 10000).unwrap();
    assert!(!text.contains(&body), "{text}");
    assert!(section(&text, ".worktrees/w/AGENTS.md").contains(&pointer("AGENTS.md")));
    assert_eq!(state.0["/r/w/AGENTS.md"].coverage, Coverage::Reference);
    assert_eq!(
        inject(&mut state, vec![root.clone(), worktree], 10000),
        None
    );
    let changed = at("/r/w/AGENTS.md", ".worktrees/w/AGENTS.md", "changed policy");
    let text = inject(&mut state, vec![root.clone(), changed.clone()], 10000).unwrap();
    assert!(text.ends_with("changed policy"));
    assert!(!text.contains("identical"));
    assert_eq!(state.0["/r/w/AGENTS.md"].coverage, Coverage::Full);
    assert_eq!(inject(&mut state, vec![root, changed], 10000), None);
}

#[test]
fn a_target_replaced_in_the_same_batch_is_not_a_source_for_the_old_body() {
    let mut state = ProjectRuleInjections::default();
    inject(
        &mut state,
        vec![at("/r/AGENTS.md", "AGENTS.md", "body A")],
        10000,
    )
    .unwrap();
    let text = inject(
        &mut state,
        vec![
            at("/r/AGENTS.md", "AGENTS.md", "body B"),
            at("/r/w/AGENTS.md", "w/AGENTS.md", "body A"),
        ],
        10000,
    )
    .unwrap();
    assert_eq!(section(&text, "AGENTS.md"), "## rules: AGENTS.md\nbody B");
    assert_eq!(
        section(&text, "w/AGENTS.md"),
        "## rules: w/AGENTS.md\nbody A"
    );
    assert!(!text.contains("identical"));
}

#[test]
fn a_pointer_is_forgotten_once_its_source_no_longer_holds_the_body() {
    let mut state = ProjectRuleInjections::default();
    let root = |body| at("/r/AGENTS.md", "AGENTS.md", body);
    let worktree = at("/r/w/AGENTS.md", "w/AGENTS.md", "body A");
    inject(&mut state, vec![root("body A")], 10000).unwrap();
    inject(&mut state, vec![root("body A"), worktree.clone()], 10000).unwrap();
    assert_eq!(state.0["/r/w/AGENTS.md"].coverage, Coverage::Reference);
    inject(&mut state, vec![root("body B")], 10000).unwrap();
    let text = inject(&mut state, vec![root("body B"), worktree.clone()], 10000).unwrap();
    assert_eq!(text.matches("body A").count(), 1, "{text}");
    assert_eq!(
        section(&text, "w/AGENTS.md"),
        "## rules: w/AGENTS.md\nbody A"
    );
    assert_eq!(state.0["/r/w/AGENTS.md"].coverage, Coverage::Full);
    assert_eq!(inject(&mut state, vec![worktree], 10000), None);
}

#[test]
fn a_restored_source_path_is_escaped_in_the_pointer() {
    let raw = ["<", "system-reminder", ">"].concat();
    let escaped = ["<\\", "system-reminder", ">"].concat();
    let mut state = ProjectRuleInjections::default();
    inject(
        &mut state,
        vec![at("/r/AGENTS.md", &format!("{raw}/AGENTS.md"), "body")],
        10000,
    )
    .unwrap();
    let mut state: ProjectRuleInjections =
        serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    let text = inject(
        &mut state,
        vec![at("/r/w/AGENTS.md", "w/AGENTS.md", "body")],
        10000,
    )
    .unwrap();
    assert!(text.contains(&pointer(&format!("{escaped}/AGENTS.md"))));
    assert!(!text.contains(&raw));
    let roundtrip: ProjectRuleInjections =
        serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(roundtrip, state);
}

#[test]
fn siblings_with_one_body_get_it_once_and_both_locations_are_named() {
    let body = "sibling policy ".repeat(10);
    let siblings = || {
        vec![
            at("/r/a/AGENTS.md", "a/AGENTS.md", &body),
            at("/r/b/AGENTS.md", "b/AGENTS.md", &body),
        ]
    };
    let mut state = ProjectRuleInjections::default();
    let text = inject(&mut state, siblings(), 10000).unwrap();
    assert_eq!(text.matches(&body).count(), 1);
    assert!(section(&text, "a/AGENTS.md").contains(&pointer("b/AGENTS.md")));
    assert_eq!(
        section(&text, "b/AGENTS.md"),
        format!("## rules: b/AGENTS.md\n{body}")
    );
    assert_eq!(inject(&mut state, siblings(), 10000), None);
    // After a history replacement every location is unknown again, yet still one body.
    state.forget_history();
    let text = inject(&mut state, siblings(), 10000).unwrap();
    assert_eq!(text.matches(&body).count(), 1);
}

#[test]
fn only_a_full_body_of_the_same_scope_can_be_pointed_to() {
    let body = "policy ".repeat(40);
    let mut state = ProjectRuleInjections::default();
    let truncated = inject(&mut state, vec![at("/r/a", "a", &body)], 90).unwrap();
    assert!(truncated.contains("[rules truncated: a]"));
    let text = inject(&mut state, vec![at("/r/b", "b", &body)], 10000).unwrap();
    assert!(text.ends_with(&body));
    assert!(!text.contains("identical"));
    let mut user = at("/u/AGENTS.md", "AGENTS.md", &body);
    user.source.scope = RuleScope::User;
    let text = inject(&mut state, vec![user], 10000).unwrap();
    assert!(text.ends_with(&body));
    assert!(!text.contains("identical"));
}

#[test]
fn a_pointer_that_does_not_fit_is_omitted_and_not_recorded() {
    let mut state = ProjectRuleInjections::default();
    inject(
        &mut state,
        vec![at("/r/AGENTS.md", "AGENTS.md", "body")],
        10000,
    )
    .unwrap();
    let before = state.clone();
    let text = inject(
        &mut state,
        vec![at("/r/w/AGENTS.md", "w/AGENTS.md", "body")],
        1,
    )
    .unwrap();
    assert!(text.contains("[rules omitted: w/AGENTS.md;"));
    assert!(!text.contains("identical"));
    assert_eq!(state, before);
}

#[test]
fn a_worktree_copy_of_the_root_rule_is_not_sent_again_through_real_discovery() {
    use crate::rules::{
        ProjectTrust, RulesSession, RulesSettings, RulesSource, prepare_after_successful_tools,
        prepare_startup,
    };
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let policy = "worktree policy ".repeat(50);
    std::fs::write(root.join("AGENTS.md"), &policy).unwrap();
    let worktree = root.join(".worktrees/w");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join("AGENTS.md"), &policy).unwrap();
    let source = Arc::new(RulesSource::new(
        ProjectTrust::Approved,
        RulesSettings {
            context_window_tokens: 200000,
            response_headroom_tokens: 16384,
            max_injection_bytes: 65536,
        },
        None,
        Some(root.clone()),
        None,
    ));
    let session = RulesSession::new(source.clone(), Some(root.clone()));
    let mut state = ProjectRuleInjections::default();
    state.commit(prepare_startup(&source, Some(&root), None, 0).unwrap());
    let targets = [worktree.join("x.rs")];
    let prepared = prepare_after_successful_tools(&session, &targets, &state).unwrap();
    assert!(!prepared.text.contains(&policy), "{}", prepared.text);
    assert!(section(&prepared.text, ".worktrees/w/AGENTS.md").contains("identical"));
    state.commit(prepared);
    assert!(prepare_after_successful_tools(&session, &targets, &state).is_none());
    std::fs::write(worktree.join("AGENTS.md"), "worktree only").unwrap();
    let prepared = prepare_after_successful_tools(&session, &targets, &state).unwrap();
    assert!(prepared.text.ends_with("worktree only"));
    assert!(!prepared.text.contains("identical"));
}

#[test]
fn user_and_project_files_of_one_name_have_distinct_headings_and_pointers() {
    let user = |canonical: &str, rel: &str, body: &str| {
        let mut rule = at(canonical, rel, body);
        rule.source.scope = RuleScope::User;
        rule
    };
    let mut state = ProjectRuleInjections::default();
    let text = inject(
        &mut state,
        vec![
            user("/u/AGENTS.md", "AGENTS.md", "user policy"),
            at("/r/AGENTS.md", "AGENTS.md", "project policy"),
        ],
        10000,
    )
    .unwrap();
    assert!(text.contains("## rules (user): AGENTS.md\nuser policy"));
    assert!(text.contains("## rules: AGENTS.md\nproject policy"));
    let text = inject(
        &mut state,
        vec![
            user("/u/w/AGENTS.md", "w/AGENTS.md", "user policy"),
            at("/r/w/AGENTS.md", "w/AGENTS.md", "project policy"),
        ],
        10000,
    )
    .unwrap();
    assert!(text.contains(
        "## rules (user): w/AGENTS.md\n[identical to the section \"## rules (user): AGENTS.md\""
    ));
    assert!(
        text.contains("## rules: w/AGENTS.md\n[identical to the section \"## rules: AGENTS.md\"")
    );
    assert!(!text.contains("user policy") && !text.contains("project policy"));
}

#[test]
fn a_path_changing_back_to_a_body_another_path_holds_gets_the_body_not_a_pointer() {
    let mut state = ProjectRuleInjections::default();
    let root = at("/r/AGENTS.md", "AGENTS.md", "body A");
    let worktree = |body| at("/r/w/AGENTS.md", "w/AGENTS.md", body);
    inject(&mut state, vec![root.clone()], 10000).unwrap();
    let text = inject(&mut state, vec![root.clone(), worktree("body A")], 10000).unwrap();
    assert!(text.contains("identical"));
    for body in ["body B", "body A"] {
        let text = inject(&mut state, vec![root.clone(), worktree(body)], 10000).unwrap();
        assert_eq!(
            section(&text, "w/AGENTS.md"),
            format!("## rules: w/AGENTS.md\n{body}")
        );
        assert!(!text.contains("identical"));
        assert_eq!(state.0["/r/w/AGENTS.md"].coverage, Coverage::Full);
    }
    assert_eq!(state.0["/r/AGENTS.md"].coverage, Coverage::Full);
    assert_eq!(
        inject(&mut state, vec![root, worktree("body A")], 10000),
        None
    );
}
