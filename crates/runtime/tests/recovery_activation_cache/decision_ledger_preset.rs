//! The Orchestrator preset's decision-registration and plan wording is a preset-only change: no
//! tool schema or order moves, so a restart onto this build is no cache boundary. A restored run
//! keeps the system text it was sent; only a run this build starts carries the new text.

#[tokio::test]
async fn decision_ledger_preset_reaches_new_runs_only_and_keeps_the_prefix() {
    super::plan_review_verdict_schema::preset_only_restart(
        "fixtures/decision-ledger/predecessor-presets",
        &["lane は自分の delegate を単位に"],
        &["lane root は `supersedes` を使えない"],
    )
    .await;
}
