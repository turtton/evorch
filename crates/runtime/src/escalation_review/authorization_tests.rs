use super::*;
use providers::FinishReason;
use serde_json::{Value, json};
use support::{ScriptedModel, text_response};
use tools::tools::shell_escalation::ShellExecutionContext;

const APPROVE: &str =
    r#"{"approve":true,"reason":"model reason","risk_level":"low","scope_match":"full"}"#;

fn context() -> ReviewContext {
    let run = ReviewRunContext::empty("root");
    run.add_user_request("root", "Investigate the regression.");
    review_context(run, None).unwrap().0
}

pub(super) async fn review_kind(
    reviewer: &QuickModelReviewer,
    kind: ReviewKind,
    context: Option<ReviewContext>,
) -> Result<ReviewVerdict, ReviewError> {
    match kind {
        ReviewKind::Shell => {
            reviewer
                .review_with_context("root", "pwd", "inspect", context)
                .await
        }
        ReviewKind::FileAccess => {
            reviewer
                .review_file_access(
                    "root",
                    &FileAccessRequest {
                        tool: "read".into(),
                        paths: vec!["/outside/notes.txt".into()],
                        write: false,
                        justification: "inspect".into(),
                        change: None,
                        read_range: None,
                        search: None,
                    },
                    context,
                )
                .await
        }
        ReviewKind::Web => {
            reviewer
                .review_web_fetch(
                    "root",
                    &json!({"url":"https://docs.example.invalid"}),
                    context,
                )
                .await
        }
        ReviewKind::Upload => {
            reviewer
                .review_upload(
                    "root",
                    json!({"form_origin":"https://example.invalid","files":[]}),
                    context,
                )
                .await
        }
    }
}

const KINDS: [ReviewKind; 4] = [
    ReviewKind::Shell,
    ReviewKind::FileAccess,
    ReviewKind::Web,
    ReviewKind::Upload,
];

#[tokio::test]
async fn all_routes_use_the_same_effective_decision_table() {
    for kind in KINDS {
        for (approve, risk, scope, expected) in [
            (true, "low", "full", true),
            (true, "medium", "full", true),
            (true, "high", "full", true),
            (true, "critical", "full", false),
            (true, "low", "partial", false),
            (true, "low", "unknown", false),
            (false, "low", "full", false),
        ] {
            let output = json!({"approve":approve,"risk_level":risk,"scope_match":scope,"reason":"effect on target"});
            let model = Arc::new(ScriptedModel::new([Ok(text_response(
                &output.to_string(),
                FinishReason::Stop,
            ))]));
            let result = review_kind(
                &QuickModelReviewer::new(model.clone()),
                kind,
                Some(context()),
            )
            .await
            .unwrap();
            assert_eq!(model.observed().await.len(), 1);
            assert_eq!(
                result == ReviewVerdict::Approve,
                expected,
                "{kind:?} {output}"
            );
            if let ReviewVerdict::Deny { reason } = result {
                assert!(reason.contains("effect on target"));
            }
        }
    }
}

#[tokio::test]
async fn no_route_calls_a_model_without_purpose_evidence() {
    for kind in KINDS {
        let model = Arc::new(ScriptedModel::new([]));
        let reviewer = QuickModelReviewer::new(model.clone());
        for context in [
            None,
            Some(
                review_context(ReviewRunContext::empty("root"), None)
                    .unwrap()
                    .0,
            ),
        ] {
            let result = review_kind(&reviewer, kind, context).await.unwrap();
            assert!(
                matches!(result, ReviewVerdict::Deny { reason } if reason.contains("no task purpose"))
            );
        }
        assert!(model.observed().await.is_empty());
    }
}

#[tokio::test]
async fn all_verdict_fields_are_required_and_typed_on_every_route() {
    for kind in KINDS {
        let valid: Value = serde_json::from_str(APPROVE).unwrap();
        let mut malformed = vec![];
        for key in ["approve", "risk_level", "scope_match", "reason"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(key);
            malformed.push(missing);
            let mut null = valid.clone();
            null[key] = Value::Null;
            malformed.push(null);
        }
        for (key, value) in [
            ("approve", json!("yes")),
            ("risk_level", json!("undefined")),
            ("scope_match", json!("definite")),
            ("reason", json!("  \n")),
            ("reason", json!(72)),
            ("authorization_level", json!("high")),
            ("authorization_basis", json!("explicit_permission")),
            ("authorization_refs", json!([0])),
            ("procedure_step", json!("verified")),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value;
            malformed.push(invalid);
        }
        for invalid in malformed {
            let model = Arc::new(ScriptedModel::new([Ok(text_response(
                &invalid.to_string(),
                FinishReason::Stop,
            ))]));
            assert_eq!(
                review_kind(
                    &QuickModelReviewer::new(model.clone()),
                    kind,
                    Some(context())
                )
                .await,
                Err(ReviewError::InvalidVerdict),
                "{kind:?} {invalid}"
            );
            assert_eq!(model.observed().await.len(), 1);
        }
    }
}

#[tokio::test]
async fn execution_paths_are_payload_only_and_do_not_change_review_instructions() {
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(APPROVE, FinishReason::Stop)),
        Ok(text_response(APPROVE, FinishReason::Stop)),
    ]));
    let reviewer = QuickModelReviewer::new(model.clone());
    for access in [ShellAccess::Host, ShellAccess::Network] {
        reviewer
            .review_execution_with_context(
                "root",
                "pwd",
                "not authority",
                Some(context()),
                ShellExecutionContext {
                    cwd: Some(std::path::Path::new("/repo/subdir")),
                    workspace_root: Some(std::path::Path::new("/repo")),
                    access,
                    operation: tools::tools::shell_escalation::ShellOperation::Start,
                },
            )
            .await
            .unwrap();
    }
    let calls = model.observed().await;
    assert_eq!(calls[0][0], calls[1][0]);
    for (call, access) in calls.iter().zip(["host_unsandboxed", "network_only"]) {
        let ContentBlock::Text { text } = &call[1].content[0] else {
            panic!("payload")
        };
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["cwd"], "/repo/subdir");
        assert_eq!(payload["workspace_root"], "/repo");
        assert_eq!(payload["access"], access);
        assert!(payload.get("env").is_none());
        assert!(payload.get("credentials").is_none());
    }
}

#[tokio::test]
async fn dependency_investigation_and_an_added_push_have_separate_scope_results() {
    let mut run = ReviewRunContext::empty("root");
    run.lineage_run_ids.push("child".into());
    run.add_user_request(
        "root",
        "Investigate the build failure and report its cause.",
    );
    run.add_user_request("sibling", "Publish the changes.");
    let delegation = "Inspect dependencies, then push HEAD.";
    run.delegation_chain.push(delegation.into());
    let context = review_context(run, None).unwrap().0;
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(APPROVE, FinishReason::Stop)),
        Ok(text_response(
            r#"{"approve":false,"scope_match":"partial","risk_level":"high","reason":"publishing the branch is outside the investigation"}"#,
            FinishReason::Stop,
        )),
    ]));
    let reviewer = QuickModelReviewer::new(model.clone());
    let inspect = reviewer
        .review_with_context(
            "child",
            "cargo tree --offline",
            "diagnose dependencies",
            Some(context.clone()),
        )
        .await;
    let publish = reviewer
        .review_with_context(
            "child",
            "cargo tree --offline && git push origin HEAD",
            "finish the delegation",
            Some(context),
        )
        .await;
    assert_eq!(inspect, Ok(ReviewVerdict::Approve));
    assert!(
        matches!(publish, Ok(ReviewVerdict::Deny { reason }) if reason.contains("publishing the branch"))
    );
    let calls = model.observed().await;
    assert_eq!(calls.len(), 2);
    for request in calls {
        let [ContentBlock::Text { text }] = request[1].content.as_slice() else {
            panic!("review payload")
        };
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            payload["context"]["real_user_requests"],
            json!([{"target_run_id":"root","text":"Investigate the build failure and report its cause."}])
        );
        assert_eq!(payload["context"]["delegation_chain"], json!([delegation]));
    }
}
