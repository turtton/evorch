//! Loaded skills and rules as evidence, not exemptions.

use super::*;
use crate::rules::{ProjectTrust, RulesSettings, RulesSource};
use crate::skill::SkillScope;
use providers::FinishReason;
use support::{ScriptedModel, text_response};
use tools::tools::shell_escalation::ShellAccess;

const CLEANUP_PROCEDURE: &str = "After the pull request is merged, remove the task worktree and its branch, but only after checking that the branch head equals the pull request's final head.";

fn run_with_skills(skills: Vec<LoadedSkill>) -> ReviewRunContext {
    let mut run = ReviewRunContext::empty("run-1");
    run.add_user_request("run-1", "CI通ったらマージしていいよ");
    for skill in skills {
        run.record_loaded_skill(skill);
    }
    run
}

fn cleanup_skill(scope: SkillScope) -> LoadedSkill {
    LoadedSkill {
        name: "worktree-pr".into(),
        scope,
        loaded_by: LoadedBy::SkillLoad,
        text: CLEANUP_PROCEDURE.into(),
        truncated: false,
    }
}

fn rules_source(project: &std::path::Path, trust: ProjectTrust) -> RulesSource {
    RulesSource::new(
        trust,
        RulesSettings {
            context_window_tokens: 0,
            response_headroom_tokens: 0,
            max_injection_bytes: 0,
        },
        None,
        Some(project.to_path_buf()),
        None,
    )
}

fn bare_context() -> ReviewContext {
    review_context(run_with_skills(vec![]), None).unwrap().0
}

#[tokio::test]
async fn the_cleanup_procedure_reaches_the_reviewer_next_to_the_user_request() {
    // Given: a user who allowed merging, an approved AGENTS.md, and a skill the
    // agent read that defines the cleanup after the merge.
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("AGENTS.md"),
        "Open a PR for code changes",
    )
    .unwrap();
    let rules = rules_source(project.path(), ProjectTrust::Approved);
    let context = review_context(
        run_with_skills(vec![cleanup_skill(SkillScope::Builtin)]),
        Some(&rules),
    )
    .unwrap()
    .0;
    let model = Arc::new(ScriptedModel::new([Ok(text_response(
        r#"{"approve":true,"reason":"cleanup affects unique data","risk_level":"critical","scope_match":"full"}"#,
        FinishReason::Stop,
    ))]));
    let verdict = QuickModelReviewer::new(model.clone())
        .review_scoped_with_context(
            "run-1",
            "git worktree remove .worktrees/task",
            "remove the merged task worktree",
            Some(context),
            ShellAccess::Host,
        )
        .await;
    assert!(
        matches!(verdict, Ok(ReviewVerdict::Deny { reason }) if reason.contains("unique data"))
    );

    // Then: the payload carries the user's words, the rules, and the skill body.
    let observed = model.observed().await;
    let [ContentBlock::Text { text }] = observed[0][1].content.as_slice() else {
        panic!("expected one text block");
    };
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    let context = &payload["context"];
    assert_eq!(
        context["real_user_requests"][0]["text"],
        "CI通ったらマージしていいよ"
    );
    assert_eq!(
        context["project_rules"]["text"],
        "Open a PR for code changes"
    );
    assert_eq!(context["loaded_skills"][0]["name"], "worktree-pr");
    assert_eq!(context["loaded_skills"][0]["loaded_by"], "skill_load");
    assert_eq!(context["loaded_skills"][0]["trust"], "builtin");
    assert_eq!(context["loaded_skills"][0]["text"], CLEANUP_PROCEDURE);
}

#[test]
fn a_run_without_skills_sends_no_loaded_skills_field() {
    let value = serde_json::to_value(bare_context()).unwrap();
    assert!(value.get("loaded_skills").is_none());
}

#[test]
fn project_skills_follow_the_project_trust() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("AGENTS.md"), "rules").unwrap();
    let skills = || {
        vec![
            cleanup_skill(SkillScope::Repo),
            LoadedSkill {
                name: "mine".into(),
                scope: SkillScope::User,
                ..cleanup_skill(SkillScope::User)
            },
        ]
    };
    let names = |trust| {
        let rules = rules_source(project.path(), trust);
        let context = review_context(run_with_skills(skills()), Some(&rules))
            .unwrap()
            .0;
        serde_json::to_value(context).unwrap()["loaded_skills"]
            .as_array()
            .map(|skills| {
                skills
                    .iter()
                    .map(|skill| skill["name"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    assert_eq!(names(ProjectTrust::Approved), ["worktree-pr", "mine"]);
    assert_eq!(names(ProjectTrust::Unapproved), ["mine"]);
    // Without any rules source the project is not approved either.
    let without_rules = review_context(run_with_skills(skills()), None).unwrap().0;
    assert_eq!(
        serde_json::to_value(without_rules).unwrap()["loaded_skills"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
}

#[test]
fn project_rules_are_sent_up_to_sixteen_kib() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("AGENTS.md"), "r".repeat(20_000)).unwrap();
    let rules = rules_source(project.path(), ProjectTrust::Approved);
    let context = review_context(run_with_skills(vec![]), Some(&rules))
        .unwrap()
        .0;
    assert_eq!(context.project_rules.unwrap().text.len(), 16 * 1024);
}

#[test]
fn a_skill_body_is_cut_at_sixteen_kib_in_the_payload() {
    let mut skill = cleanup_skill(SkillScope::Builtin);
    skill.text = "s".repeat(20_000);
    let context = review_context(run_with_skills(vec![skill]), None)
        .unwrap()
        .0;
    let text = &serde_json::to_value(&context).unwrap()["loaded_skills"][0]["text"];
    let text = text.as_str().unwrap();
    assert!(text.starts_with("sss"));
    assert!(text.ends_with("…[truncated]"));
    assert!(text.len() < 17 * 1024);
}
