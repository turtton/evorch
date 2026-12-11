//! ADR 0046 PR4: the three plan verdicts, the final-review rounds and the Advisor trigger reach
//! the roles that act on them, each in one place. These tests check that the composed prompts
//! carry the contract and that the fixtures agree with it; they do not show that a model
//! follows it.

use agents::Role;
use serde_json::Value;

fn catalog() -> runtime::prompt::SystemPromptCatalog {
    runtime::prompt::build_catalog(&runtime::prompt::CatalogBuildInput {
        config: &config::Config::default(),
        user_presets_dir: None,
        available_agents: &[],
        available_skills: &[],
    })
    .expect("production catalog")
}

fn prompt(role: Role, category: Option<&str>) -> String {
    catalog()
        .system_prompt_for(role, category, "generic")
        .unwrap_or_else(|error| panic!("{role:?} {category:?}: {error}"))
}

fn cases() -> Vec<Value> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("fixtures/adr0046-pr4/review_flow.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap())
        .collect()
}

fn optional_strings<'a>(case: &'a Value, key: &str) -> Vec<&'a str> {
    case.get(key).map(strings).unwrap_or_default()
}

/// Terms a role must be given, and terms that belong to someone else or to a later PR.
#[test]
fn each_role_receives_its_part_of_the_review_flow_contract() {
    let orchestrator = prompt(Role::Orchestrator, None);
    for term in [
        "承認・条件付き承認・差し戻しの三値",
        "Worker と実装後の最終 Reviewer の両方に添付する",
        "旧形式の「修正要求」など）は差し戻しとして扱う",
        "新しい output_ref",
        "追加・緩和・言い換え",
        "最大 3 ラウンド",
        "lane 検証、goal・lesson の review、ツール実行の審査には適用しない",
        "主担当 Worker",
        "review_of",
        "対象版・前回の must・修正結果",
        "未受入で止め",
        "working note",
        "前の判定根拠とラウンド数を引き継ぐ",
        "削った項目の一覧を付けた圧縮改訂",
        "抜粋・要約で代用しない",
        "添付できない旧版は引き渡しの対象から外し",
        "新しい output_ref で、通常の審査と引き渡しの手順に戻る",
        "添付できる版を守るため",
    ] {
        assert!(orchestrator.contains(term), "Orchestrator: {term}");
    }
    // The verdict criteria stay with the plan reviewer; the Advisor trigger is counted in
    // advisor_stuck_points_reach_the_orchestrator_once_and_the_advisor.
    for absent in ["Conditional approval", "submit_plan", "scratch"] {
        assert!(!orchestrator.contains(absent), "Orchestrator: {absent}");
    }

    let planner = prompt(Role::Planner, None);
    for term in [
        "制約の候補",
        "条件 ID ごとの反映箇所",
        "最終応答本文",
        "32KiB",
        "48KiB",
        "「条件 ID → 反映した節」の 1 行",
        "再掲せず",
        "1 か所にまとめる",
        "前の版から増えたバイト数",
        "専用 scratch",
        "試作",
    ] {
        assert!(planner.contains(term), "Planner: {term}");
    }
    // The Planner returns its plan in the body; the file submission of #1179 is not part of it.
    assert!(!planner.contains("submit_plan"), "Planner: submit_plan");

    let worker = prompt(Role::Worker, Some("wide"));
    for term in ["制約ごとの証拠", "計画からの逸脱", "指摘ごとの修正結果"] {
        assert!(worker.contains(term), "Worker: {term}");
    }

    let final_reviewer = prompt(Role::Reviewer, None);
    for term in [
        "前回の must が対象版で解消されたか",
        "承認 / 修正要求",
        "今回の修正で入った",
        "観点タグ",
        "`パス:行番号` — 内容",
    ] {
        assert!(final_reviewer.contains(term), "Reviewer: {term}");
    }
    // The final review is pass / fail; the three verdicts are for plan review only.
    for absent in ["Conditional approval", "条件付き承認"] {
        assert!(!final_reviewer.contains(absent), "Reviewer: {absent}");
    }

    let plan_reviewer = prompt(Role::Reviewer, Some("plan-review"));
    for term in [
        "**Approve**",
        "**Conditional approval**",
        "**Send back**",
        "replace the base approve / request-changes conclusion",
        "exactly one fix and a named way to check its reflection",
        "needs no new design decision, investigation or user decision",
        "nobody re-reviews it; the parent checks that each condition is reflected",
        "sends anything beyond them",
        "return no constraint list",
    ] {
        assert!(plan_reviewer.contains(term), "plan-review: {term}");
    }

    let advisor = prompt(Role::Advisor, None);
    assert!(advisor.contains("R2 不合格"));
    assert!(advisor.contains("別 context"));
    let requirements = prompt(Role::Advisor, Some("requirements"));
    assert!(requirements.contains("受入条件の解釈"));
    let optimization = prompt(Role::Advisor, Some("optimization"));
    assert!(optimization.contains("技術的な不一致・修正方法"));
    assert!(optimization.contains("確認の実行は作業を担当するロールが行う"));
}

/// Every fixture case is backed by a rule the composed Orchestrator prompt actually carries,
/// and each fixture agrees with the counting rule and the constraint-handling rule.
#[test]
fn review_flow_fixtures_are_backed_by_the_orchestrator_prompt_and_the_adr_rules() {
    let orchestrator = prompt(Role::Orchestrator, None);
    let cases = cases();
    let ids: Vec<&str> = cases.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "plan-approve",
            "plan-conditional-all-reflected",
            "plan-conditional-unreflected",
            "plan-conditional-needs-new-decision",
            "plan-send-back",
            "final-r1-pass",
            "final-r2-fail-consult",
            "final-r3-fail-stop",
        ]
    );
    for case in &cases {
        let id = case["id"].as_str().unwrap();
        for rule in strings(&case["prompt_rules"]) {
            assert!(orchestrator.contains(rule), "{id}: {rule}");
        }
        if case["stage"] == "plan" {
            plan_case_follows_the_rules(id, case);
        } else {
            final_case_follows_the_rules(id, case);
        }
    }
}

fn plan_case_follows_the_rules(id: &str, case: &Value) {
    let verdict = case["reviewer_verdict"].as_str().unwrap();
    let conditions = optional_strings(case, "conditions");
    let reviewer = strings(&case["reviewer_constraints"]);
    let passed = strings(&case["passed_to_worker"]);
    // Whatever the Worker is given, the final Reviewer is given too, unchanged.
    assert_eq!(strings(&case["passed_to_final_reviewer"]), passed, "{id}");
    let reflected = optional_strings(case, "reflected");
    let action = case["parent_action"].as_str().unwrap();
    let all_reflected = conditions.iter().all(|c| reflected.contains(c));
    let changed_beyond = case.get("out_of_condition_changes") == Some(&Value::Bool(true));

    // The verdict is one of the three and carries what that verdict must carry.
    let (carries_list, carries_conditions) = if verdict.starts_with("**Approve**") {
        (true, false)
    } else if verdict.starts_with("**Conditional approval**") {
        (true, true)
    } else {
        assert!(verdict.starts_with("**Send back**"), "{id}");
        (false, false)
    };
    assert_eq!(
        verdict.contains("Final constraint list"),
        carries_list,
        "{id}"
    );
    assert_eq!(verdict.contains("Conditions:"), carries_conditions, "{id}");
    for condition in &conditions {
        assert!(
            verdict.contains(&format!("- {condition} |")),
            "{id}: {condition}"
        );
    }
    assert_eq!(reviewer.is_empty(), !carries_list, "{id}");

    // The parent passes the Reviewer's list unchanged, or nothing: it never adds or relaxes.
    assert!(passed.is_empty() || passed == reviewer, "{id}");
    // Work starts only on approval, or on conditions all reflected with nothing else changed.
    let may_start = carries_list && (!carries_conditions || (all_reflected && !changed_beyond));
    assert_eq!(!passed.is_empty(), may_start, "{id}");
    // A new Reviewer is started only for the cases the prompt names.
    let rereview = (carries_conditions && changed_beyond) || !carries_list;
    assert_eq!(
        case["new_reviewer_started"].as_bool().unwrap(),
        carries_conditions && changed_beyond,
        "{id}"
    );
    let expected_action = match (carries_list, carries_conditions, may_start, rereview) {
        (true, false, true, _) => "attach_plan_and_reviewer_list_to_worker",
        (true, true, true, _) => "attach_revised_plan_and_reviewer_list_to_worker",
        (true, true, false, true) => "independent_rereview_with_new_reviewer",
        (true, true, false, false) => "withhold_from_worker",
        (false, ..) => "replan_then_independent_review",
        _ => unreachable!("{id}"),
    };
    assert_eq!(action, expected_action, "{id}");
}

/// ADR 0046 section 5: the same Reviewer continues across rounds, so an out is a failed final
/// verdict of one round, whatever its must count; a redelivery of that verdict, plan verdicts,
/// CI notices and model failures are not outs.
fn final_case_follows_the_rules(id: &str, case: &Value) {
    let mut failed_rounds = Vec::new();
    for event in case["events"].as_array().unwrap() {
        if event["event"] == "verdict" && event["stage"] == "final" && event["result"] == "fail" {
            let round = (
                event["reviewer"].as_str().unwrap(),
                event["round"].as_u64().unwrap(),
            );
            if !failed_rounds.contains(&round) {
                failed_rounds.push(round);
            }
        }
    }
    let outs = failed_rounds.len();
    assert_eq!(outs as u64, case["outs"].as_u64().unwrap(), "{id}");
    let expected = match outs {
        0 => "finish",
        1 => "fix_then_next_round",
        2 => "consult_advisor_before_fix",
        _ => "stop_unaccepted_report_to_user",
    };
    assert_eq!(case["parent_action"], expected, "{id}");
}

/// The `module-fix` trial: the Orchestrator learns when it may choose the category, as the one
/// exception to "no category for a settled fix", and what to hand over; the Worker with the
/// category gets its overlay, and only that Worker. The final-review rule is left as it was.
#[test]
fn module_fix_rules_reach_the_orchestrator_and_the_worker_once() {
    let orchestrator = prompt(Role::Orchestrator, None);
    let exception = "（下の module-fix の試行条件をすべて満たす場合を除く）";
    assert_eq!(orchestrator.matches(exception).count(), 1);
    let bullets: Vec<&str> = orchestrator
        .lines()
        .filter(|line| line.trim_start().starts_with("- module-fix"))
        .collect();
    let [trial, handover] = bullets.as_slice() else {
        panic!("two module-fix rules, not {bullets:?}")
    };
    assert_eq!(
        orchestrator
            .matches("上の「確定した定型でない修正はカテゴリなし」の唯一の例外")
            .count(),
        1
    );
    for term in [
        "承認済みの試行 profile",
        "受付期間中に登録し module-fix 群に割り当てた案件",
        "module-fix が無いものとして上の基準で選び",
        "受付の締切・停止後は新たに割り当てない",
        "公開 API・永続形式・権限境界・並行性の意味を新しく決める仕事",
        "「短そう」「安く済ませたい」を理由にしない",
    ] {
        assert_eq!(trial.matches(term).count(), 1, "{term}");
    }
    for term in [
        "目的と期待値の根拠（観測事実と推測を分ける）",
        "境界（担当モジュール・関連テスト・維持する外部契約・対象外）",
        "追補は、証拠の添付漏れか特定済みの局所修正に限り同じ Worker に 1 回まで",
        "カテゴリなしの新しい Worker に引き継ぎ、その Worker を R1 の主担当（review_of）にする",
        "R1 の主担当と、それに基づく対抗 Reviewer の選び方は変えない",
        "最終レビューのラウンド規則どおり前の判定根拠とラウンド数を引き継ぐ",
    ] {
        assert_eq!(handover.matches(term).count(), 1, "{term}");
    }
    // The rounds of the final review are the rules that were already there.
    for term in [
        "最大 3 ラウンド",
        "最初のラウンドで主担当 Worker を決め（delegate の review_of）、最後まで変えない",
        "別の Reviewer が必要になっても、前の判定根拠とラウンド数を引き継ぐ",
    ] {
        assert_eq!(orchestrator.matches(term).count(), 1, "{term}");
    }
    // No model is named by either rule.
    for text in [trial, handover] {
        for model in [
            "gpt", "claude", "glm", "kimi", "gemini", "sonnet", "opus", "haiku", "codex",
        ] {
            assert!(!text.to_lowercase().contains(model), "{model}");
        }
    }
    let overlay = "# Module-fix カテゴリオーバーレイ";
    let worker = prompt(Role::Worker, Some("module-fix"));
    assert_eq!(worker.matches(overlay).count(), 1);
    for term in [
        "モジュール内のどの経路をどう直すかは任されています",
        "別モジュールへの実装変更、仕様の選択、新しい許可が不可欠と分かったら、書き広げる前に親へ返す",
        "必要な証拠が欠ければ「未検証」と書き「完了」としない",
        "最終受入は独立した Reviewer が行う",
    ] {
        assert_eq!(worker.matches(term).count(), 1, "{term}");
    }
    for category in [None, Some("quick"), Some("wide"), Some("focused")] {
        assert!(
            !prompt(Role::Worker, category).contains(overlay),
            "{category:?}"
        );
    }
    assert!(!orchestrator.contains(overlay));
}
