//! ADR 0002 ケイパビリティ境界の完全マトリックステスト。
//!
//! v0.2 の 5 ロール (Orchestrator / Explorer / Worker / Reviewer / WebResearcher) について
//! 許可ツール集合・拒否ツール・委譲可否を検証する。
//! WebResearcher は v0.2 で `Role` variant として追加され、
//! Orchestrator は web_fetch を持つ (ADR 0002 2026-09-03 補足)。

use std::collections::BTreeSet;

use agents::{CapabilityDecision, Role, RoleCapabilities};

#[path = "support/capability_tools.rs"]
mod capability_tools;
use capability_tools::*;

/// Denied 判定の機械消費フィールド (role_name / tool) と拒否理由の存在を検証する。
fn assert_denied(decision: CapabilityDecision, expected_role: &str, expected_tool: &str) {
    match decision {
        CapabilityDecision::Allowed => {
            panic!(
                "Denied を期待しましたが Allowed が返りました: {expected_role} / {expected_tool}"
            );
        }
        CapabilityDecision::Denied {
            role_name,
            tool,
            reason,
        } => {
            assert_eq!(role_name, expected_role, "role_name が一致しません");
            assert_eq!(tool, expected_tool, "tool が一致しません");
            assert!(!reason.is_empty(), "拒否理由が空です");
        }
    }
}

/// 期待値のツール集合を BTreeSet<String> として構築する。
fn tool_set(tools: &[&str]) -> BTreeSet<String> {
    tools.iter().map(|&tool| tool.to_string()).collect()
}

#[test]
fn role_names_are_stable_identifiers() {
    // Given: v0.2 の 5 ロール
    // When: name() を呼び出す
    // Then: ADR 0002 のロール名識別子が返る
    assert_eq!(Role::Orchestrator.name(), "Orchestrator");
    assert_eq!(Role::Explorer.name(), "Explorer");
    assert_eq!(Role::Worker.name(), "Worker");
    assert_eq!(Role::Reviewer.name(), "Reviewer");
    assert_eq!(Role::WebResearcher.name(), "WebResearcher");
}

#[test]
fn orchestrator_allows_exactly_adr_0002_tools() {
    // Given: Orchestrator ロール (委譲と調査のみを担う)
    // When: ケイパビリティのツール集合と全ツールの判定を検査する
    // Then: ADR 0002 のツール集合と完全一致し、全ツールが Allowed になる
    let caps = Role::Orchestrator.capabilities();
    assert_eq!(caps.allowed_tools, tool_set(ORCHESTRATOR_TOOLS));
    for &tool in ORCHESTRATOR_TOOLS {
        assert_eq!(
            caps.check_tool(Role::Orchestrator.name(), tool),
            CapabilityDecision::Allowed
        );
    }
}

#[test]
fn orchestrator_denies_mutation_tools() {
    // Given: Orchestrator ロール (ADR 0002: mutation tool を持たせない)
    // When: edit / shell の使用可否を問い合わせる
    // Then: 両方とも role_name / tool 入りの Denied になる
    let caps = Role::Orchestrator.capabilities();
    for tool in ["write", "edit", "apply_patch", "shell"] {
        assert_denied(caps.check_tool("Orchestrator", tool), "Orchestrator", tool);
    }
}

#[test]
fn orchestrator_denies_web_search_but_allows_web_fetch() {
    // Given: Orchestrator ロール (ADR 0002 2026-09-03 補足: web_fetch のみ持ち、
    //        web_search は WebResearcher 専用)
    // When: web_search / web_fetch の使用可否を問い合わせる
    // Then: web_search は Denied、web_fetch は Allowed になる
    let caps = Role::Orchestrator.capabilities();
    assert_denied(
        caps.check_tool("Orchestrator", "web_search"),
        "Orchestrator",
        "web_search",
    );
    assert_eq!(
        caps.check_tool("Orchestrator", "web_fetch"),
        CapabilityDecision::Allowed
    );
}

#[test]
fn explorer_allows_exactly_adr_0002_tools() {
    // Given: Explorer ロール (読み取り専用の調査役)
    // When: ケイパビリティのツール集合と全ツールの判定を検査する
    // Then: ADR 0002 のツール集合 (read / grep) と完全一致し、全ツールが Allowed になる
    let caps = Role::Explorer.capabilities();
    assert_eq!(caps.allowed_tools, tool_set(EXPLORER_TOOLS));
    for &tool in EXPLORER_TOOLS {
        assert_eq!(
            caps.check_tool(Role::Explorer.name(), tool),
            CapabilityDecision::Allowed
        );
    }
}

#[test]
fn explorer_denies_mutation_delegation_and_messaging_tools() {
    // Given: Explorer ロール (read / search のみ、write / edit / delegate / messaging は拒否)
    // When: edit / shell / delegate / send / inbox の使用可否を問い合わせる
    // Then: すべて Denied になる
    let caps = Role::Explorer.capabilities();
    for tool in [
        "write",
        "edit",
        "apply_patch",
        "shell",
        "delegate",
        "send",
        "inbox",
    ] {
        assert_denied(caps.check_tool("Explorer", tool), "Explorer", tool);
    }
}

#[test]
fn explorer_denies_skill_load() {
    // Given: Explorer ロール
    // When: skill_load の使用可否を問い合わせる
    // Then: Denied になる
    let caps = Role::Explorer.capabilities();

    assert_denied(
        caps.check_tool("Explorer", "skill_load"),
        "Explorer",
        "skill_load",
    );
}

#[test]
fn worker_allows_exactly_adr_0002_tools() {
    // Given: Worker ロール (ワークスペース read-write の実装役)
    // When: ケイパビリティのツール集合と全ツールの判定を検査する
    // Then: ADR 0002 のツール集合と完全一致し、全ツールが Allowed になる
    let caps = Role::Worker.capabilities();
    assert_eq!(caps.allowed_tools, tool_set(WORKER_TOOLS));
    for &tool in WORKER_TOOLS {
        assert_eq!(
            caps.check_tool(Role::Worker.name(), tool),
            CapabilityDecision::Allowed
        );
    }
}

#[test]
fn worker_allows_mutation_tools() {
    // Given: Worker ロール (ファイル編集ツールを持つ唯一のロール)
    // When: write / edit / apply_patch / shell の使用可否を問い合わせる
    // Then: すべて Allowed になる
    let caps = Role::Worker.capabilities();
    for tool in ["write", "edit", "apply_patch", "shell"] {
        assert_eq!(caps.check_tool("Worker", tool), CapabilityDecision::Allowed);
    }
}

#[test]
fn worker_denies_delegation_tools() {
    // Given: Worker ロール (委譲は Orchestrator のみが持つ)
    // When: delegate の使用可否を問い合わせる
    // Then: Denied になる
    let caps = Role::Worker.capabilities();
    assert_denied(caps.check_tool("Worker", "delegate"), "Worker", "delegate");
}

#[test]
fn worker_allows_escalate() {
    // Given: Worker ロール
    // When: handoff_to_lane の使用可否を問い合わせる
    // Then: Allowed になる
    let caps = Role::Worker.capabilities();

    assert_eq!(
        caps.check_tool(Role::Worker.name(), "handoff_to_lane"),
        CapabilityDecision::Allowed
    );
}

#[test]
fn orchestrator_denies_escalate() {
    // Given: Orchestrator ロール
    // When: handoff_to_lane の使用可否を問い合わせる
    // Then: Denied になる
    let caps = Role::Orchestrator.capabilities();

    assert_denied(
        caps.check_tool(Role::Orchestrator.name(), "handoff_to_lane"),
        Role::Orchestrator.name(),
        "handoff_to_lane",
    );
}

#[test]
fn reviewer_allows_exactly_adr_0002_tools() {
    // Given: Reviewer ロール (生成と独立したレビュー役)
    // When: ケイパビリティのツール集合と全ツールの判定を検査する
    // Then: ツール集合 (read / grep / shell / git_diff / run_js ほか) と完全一致し、全ツールが Allowed になる
    let caps = Role::Reviewer.capabilities();
    assert_eq!(caps.allowed_tools, tool_set(REVIEWER_TOOLS));
    for &tool in REVIEWER_TOOLS {
        assert_eq!(
            caps.check_tool(Role::Reviewer.name(), tool),
            CapabilityDecision::Allowed
        );
    }
}

#[test]
fn reviewer_allows_git_diff() {
    // Given: Reviewer ロール (差分を読んでレビューする)
    // When: git_diff の使用可否を問い合わせる
    // Then: Allowed になる
    let caps = Role::Reviewer.capabilities();
    assert_eq!(
        caps.check_tool("Reviewer", "git_diff"),
        CapabilityDecision::Allowed
    );
}

#[test]
fn reviewer_allows_shell_for_diff_and_targeted_test_runs() {
    // Given: Reviewer ロール (差分・ログの確認と対象を絞ったテスト実行に shell を使う)
    // When: shell の使用可否を問い合わせる
    // Then: Allowed になる
    let caps = Role::Reviewer.capabilities();
    assert_eq!(
        caps.check_tool("Reviewer", "shell"),
        CapabilityDecision::Allowed
    );
}

#[test]
fn reviewer_denies_direct_edit_tools_and_messaging() {
    // Given: Reviewer ロール (write / edit / apply_patch は持たず、メッセージ交換もしない)
    // When: write / edit / apply_patch / send / inbox の使用可否を問い合わせる
    // Then: すべて Denied になる
    let caps = Role::Reviewer.capabilities();
    for tool in ["write", "edit", "apply_patch", "send", "inbox"] {
        assert_denied(caps.check_tool("Reviewer", tool), "Reviewer", tool);
    }
}

#[test]
fn reviewer_denies_skill_load() {
    // Given: Reviewer ロール
    // When: skill_load の使用可否を問い合わせる
    // Then: Denied になる
    let caps = Role::Reviewer.capabilities();

    assert_denied(
        caps.check_tool("Reviewer", "skill_load"),
        "Reviewer",
        "skill_load",
    );
}

#[test]
fn web_researcher_allows_exactly_adr_0002_tools() {
    // Given: WebResearcher ロール (v0.2 の調査役、web_search / web_fetch を持つ)
    // When: ケイパビリティのツール集合と全ツールの判定を検査する
    // Then: ADR 0002 (2026-09-03 補足) のツール集合と完全一致し、全ツールが Allowed になる
    let caps = Role::WebResearcher.capabilities();
    assert_eq!(caps.allowed_tools, tool_set(LIBRARIAN_TOOLS));
    for &tool in LIBRARIAN_TOOLS {
        assert_eq!(
            caps.check_tool(Role::WebResearcher.name(), tool),
            CapabilityDecision::Allowed
        );
    }
}

#[test]
fn explorer_and_web_researcher_keep_ask_user_but_omit_the_other_common_tools() {
    // Given: the common tools, of which the two one-shot investigators keep only ask_user
    // When: each role's capabilities are queried for them
    // Then: Explorer and WebResearcher are denied the rest; every other role holds all of them
    for role in [Role::Explorer, Role::WebResearcher] {
        let caps = role.capabilities();
        assert_eq!(
            caps.check_tool(role.name(), "ask_user"),
            CapabilityDecision::Allowed
        );
        for &tool in WITHHELD_FROM_INVESTIGATORS {
            assert_denied(caps.check_tool(role.name(), tool), role.name(), tool);
        }
        assert_eq!(
            role.withheld_common_tools(),
            WITHHELD_FROM_INVESTIGATORS
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect()
        );
    }
    for role in [
        Role::Orchestrator,
        Role::Worker,
        Role::Reviewer,
        Role::Planner,
        Role::Advisor,
        Role::MultimodalLooker,
        Role::Evaluator,
    ] {
        let caps = role.capabilities();
        for tool in agents::COMMON_TOOLS {
            assert_eq!(
                caps.check_tool(role.name(), tool),
                CapabilityDecision::Allowed,
                "{} {tool}",
                role.name()
            );
        }
        assert!(role.withheld_common_tools().is_empty(), "{}", role.name());
    }
}

#[test]
fn web_researcher_denies_mutation_and_delegation_tools() {
    // Given: WebResearcher ロール (read / grep と web_search / web_fetch のみ、
    //        mutation / 委譲 / messaging は拒否)
    // When: edit / shell / delegate / send の使用可否を問い合わせる
    // Then: すべて Denied になる
    let caps = Role::WebResearcher.capabilities();
    for tool in ["write", "edit", "apply_patch", "shell", "delegate", "send"] {
        assert_denied(
            caps.check_tool("WebResearcher", tool),
            "WebResearcher",
            tool,
        );
    }
}

#[test]
fn apply_patch_is_allowed_exactly_where_edit_and_write_are() {
    // Given: 追加ロールを含む全ロール
    // When: apply_patch / edit / write の使用可否を問い合わせる
    // Then: apply_patch は edit と write の両方が許可されるロール (Worker) でだけ許可される
    for role in [
        Role::Orchestrator,
        Role::Explorer,
        Role::Worker,
        Role::Reviewer,
        Role::WebResearcher,
        Role::Planner,
        Role::Advisor,
        Role::MultimodalLooker,
        Role::Evaluator,
    ] {
        let caps = role.capabilities();
        let allowed = |tool| caps.check_tool(role.name(), tool) == CapabilityDecision::Allowed;
        assert_eq!(
            allowed("apply_patch"),
            allowed("edit") && allowed("write"),
            "{}",
            role.name()
        );
        assert_eq!(
            allowed("apply_patch"),
            role == Role::Worker,
            "{}",
            role.name()
        );
        if !allowed("apply_patch") {
            assert_denied(
                caps.check_tool(role.name(), "apply_patch"),
                role.name(),
                "apply_patch",
            );
        }
    }
}

#[test]
fn only_orchestrator_can_delegate() {
    // Given: v0.2 の 5 ロール
    // When: 各ロールの委譲可否を参照する
    // Then: Orchestrator のみ true になる (ADR 0002)
    assert!(Role::Orchestrator.capabilities().can_delegate);
    assert!(!Role::Explorer.capabilities().can_delegate);
    assert!(!Role::Worker.capabilities().can_delegate);
    assert!(!Role::Reviewer.capabilities().can_delegate);
    assert!(!Role::WebResearcher.capabilities().can_delegate);
}

#[test]
fn role_capabilities_new_collects_tools_into_a_btreeset() {
    // Given: &str ツール名のイテレータ
    // When: RoleCapabilities::new でケイパビリティを構築する
    // Then: ツールは BTreeSet<String> に収集され、can_delegate が反映される
    let caps = RoleCapabilities::new(["read", "grep"], false);
    assert_eq!(caps.allowed_tools, tool_set(&["read", "grep"]));
    assert!(!caps.can_delegate);
}

#[test]
fn web_researcher_role_is_defined_via_capabilities_only() {
    // Given: v0.2 の WebResearcher ロール (ADR 0002 2026-09-03 補足: read / grep と
    //        web_search / web_fetch を持ち、委譲は不可)
    // When: Role::WebResearcher のケイパビリティを参照する
    // Then: 境界チェックは RoleCapabilities 経由で機能し、委譲は不可になる
    let caps = Role::WebResearcher.capabilities();
    assert_eq!(
        caps.check_tool("WebResearcher", "read"),
        CapabilityDecision::Allowed
    );
    assert_denied(
        caps.check_tool("WebResearcher", "edit"),
        "WebResearcher",
        "edit",
    );
    assert!(!caps.can_delegate);
}
