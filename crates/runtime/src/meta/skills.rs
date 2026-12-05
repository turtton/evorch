//! skill 本文・バンドルリソースを読み出す `skill_load` メタ操作ハンドラ (issue #53)。

use std::sync::Arc;

use providers::{ContentBlock, Role as MessageRole, ToolResultContent};
use serde::Deserialize;

use super::{DispatchResult, error, parse, success};
use crate::agent_loop::LoopState;
use crate::context::AgentContext;
use crate::escalation_review::LoadedBy;
use crate::skill::{SkillRegistry, render_skill_fence};

/// 同じ本文が System の `## Skills` に inline 済みのときに返す案内。
const IN_SYSTEM_NOTICE: &str = "The same skill body is already in your system prompt under \"## Skills\"; it is not repeated here.";

/// 同じ本文を返した `skill_load` の結果が可視履歴に残っているときに返す案内。
/// 結果が文脈から消えた場合に備え、再度呼べば本文が返ることを伝える。
const IN_HISTORY_NOTICE: &str = "Already returned by an earlier skill_load in this conversation (unchanged); the body is not repeated. If that result is no longer in your context, call skill_load again to get the body.";

#[derive(Deserialize)]
pub(super) struct SkillLoadArgs {
    name: String,
    #[serde(default)]
    resource: Option<String>,
}

pub(super) fn skill_load(state: &LoopState, input: serde_json::Value) -> DispatchResult {
    if let Some(reason) = input
        .get("name")
        .and_then(serde_json::Value::as_str)
        .and_then(|name| state.revoked_skill(name))
    {
        return error(reason);
    }
    let body_name = input
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|_| input.get("resource").is_none_or(serde_json::Value::is_null))
        .map(str::to_owned);
    let dispatch = skill_load_with_registry(state.skills(), input);
    if let Some(name) = body_name
        && !dispatch.result.is_error
    {
        // 証跡は短縮の前に実本文で記録する。
        state.record_review_skill(&name, LoadedBy::SkillLoad, dispatch.result.content.clone());
        if let Some(notice) = visible_body_notice(&state.context, &name, &dispatch.result.content) {
            return success(notice);
        }
    }
    dispatch
}

/// 今回返すはずの本文が、モデルに送る窓ですでに見えているなら案内文を返す。
/// 状態は持たず、`visible_messages()` だけで判定する。圧縮・復元・role-chain 切替で
/// 窓から本文が消えれば `None` になり、本文を返し直す。
fn visible_body_notice(context: &AgentContext, name: &str, body: &str) -> Option<&'static str> {
    let visible = context.visible_messages();
    let fence = render_skill_fence(name, body);
    let in_system = visible
        .iter()
        .filter(|message| message.role == MessageRole::System)
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Text { text } if text.contains(&fence)));
    if in_system {
        return Some(IN_SYSTEM_NOTICE);
    }
    returned_in_history(&visible, name, body).then_some(IN_HISTORY_NOTICE)
}

/// 同じ tool batch 内で、同名・本文要求の `skill_load` 呼び出しと、その call ID の
/// 成功結果が今回の本文と完全一致するものが窓に残っているか。
fn returned_in_history(visible: &[providers::Message], name: &str, body: &str) -> bool {
    let mut pending: Vec<&str> = Vec::new();
    for message in visible {
        match message.role {
            MessageRole::Assistant => {
                pending = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse {
                            id,
                            name: tool,
                            input,
                        } if tool == "skill_load" && requests_body_of(input, name) => {
                            Some(id.as_str())
                        }
                        _ => None,
                    })
                    .collect();
            }
            MessageRole::User => {
                let mut has_result = false;
                for block in &message.content {
                    let ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                    } = block
                    else {
                        continue;
                    };
                    // A failed result still belongs to the batch; only a success can match.
                    has_result = true;
                    if !is_error
                        && pending.contains(&tool_call_id.as_str())
                        && matches!(
                            content.as_slice(),
                            [ToolResultContent::Text { text }] if text == body
                        )
                    {
                        return true;
                    }
                }
                if !has_result {
                    pending.clear();
                }
            }
            _ => {}
        }
    }
    false
}

fn requests_body_of(input: &serde_json::Value, name: &str) -> bool {
    input.get("name").and_then(serde_json::Value::as_str) == Some(name)
        && input.get("resource").is_none_or(serde_json::Value::is_null)
}

/// レジストリを引数に取る内部実装。LoopState は agent_loop モジュール外から
/// 構築できないため、単体テストはレジストリを直接渡すこの関数を検査する。
fn skill_load_with_registry(
    skills: Option<&Arc<SkillRegistry>>,
    input: serde_json::Value,
) -> DispatchResult {
    let args = match parse::<SkillLoadArgs>(input) {
        Ok(args) => args,
        Err(message) => return error(message),
    };
    let Some(registry) = skills else {
        return error("skill registry is not configured");
    };
    let Some(entry) = registry.get(&args.name) else {
        return error(registry.unknown_skill_message(&args.name));
    };
    let loaded = match &args.resource {
        Some(reference) => entry
            .read_resource(reference)
            .map_err(|load_error| load_error.to_string()),
        None => registry
            .load_body(&args.name)
            .map_err(|load_error| load_error.to_string()),
    };
    match loaded {
        Ok(content) => success(content),
        Err(load_error) => error(load_error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use serde_json::json;
    use tempfile::tempdir;

    use providers::{ContentBlock, Message, Role as MessageRole};

    use super::{IN_SYSTEM_NOTICE, skill_load_with_registry, visible_body_notice};
    use crate::Role;
    use crate::context::{AgentContext, CompactionCheckpoint};
    use crate::meta::Terminal;
    use crate::run::RunId;
    use crate::skill::{SkillRegistry, SkillScope, discover_skills, render_skills_section};

    /// 本文と references/note.md を持つ `demo` skill 1 件のレジストリを組み立てる。
    fn demo_registry() -> (Arc<SkillRegistry>, tempfile::TempDir) {
        let root = tempdir().unwrap();
        let skills = root.path().join("skills");
        let skill_dir = skills.join("demo");
        fs::create_dir_all(skill_dir.join("references")).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\nDEMO BODY SENTINEL\n",
        )
        .unwrap();
        fs::write(
            skill_dir.join("references").join("note.md"),
            "DEMO REFERENCE SENTINEL\n",
        )
        .unwrap();
        let registry = discover_skills(&[(SkillScope::Repo, skills)]);
        (Arc::new(registry), root)
    }

    // Given: demo skill を持つレジストリ
    // When:  {"name":"demo"} で skill_load を呼ぶ (stage 2)
    // Then:  frontmatter を含まない本文が success で返り run は継続指示になる
    #[test]
    fn skill_load_returns_body_without_frontmatter() {
        let (registry, _root) = demo_registry();

        let dispatch = skill_load_with_registry(Some(&registry), json!({ "name": "demo" }));

        assert!(!dispatch.result.is_error);
        assert_eq!(dispatch.result.content, "DEMO BODY SENTINEL\n");
        assert!(matches!(dispatch.terminal, Terminal::Continue));
    }

    // Given: references/note.md を持つ demo skill
    // When:  resource 付きで skill_load を呼ぶ (stage 3)
    // Then:  リソースファイルの内容が success で返る
    #[test]
    fn skill_load_resource_returns_resource_content() {
        let (registry, _root) = demo_registry();

        let dispatch = skill_load_with_registry(
            Some(&registry),
            json!({ "name": "demo", "resource": "references/note.md" }),
        );

        assert!(!dispatch.result.is_error);
        assert_eq!(dispatch.result.content, "DEMO REFERENCE SENTINEL\n");
    }

    // Given: demo skill と 2 階層目のリファレンス
    // When:  references/a/b.md を要求する
    // Then:  形状規約違反の型付きエラーで拒否される
    #[test]
    fn skill_load_rejects_reference_beyond_one_directory_level() {
        let (registry, _root) = demo_registry();

        let dispatch = skill_load_with_registry(
            Some(&registry),
            json!({ "name": "demo", "resource": "references/a/b.md" }),
        );

        assert!(dispatch.result.is_error);
        assert!(
            dispatch.result.content.contains("リファレンスが不正です"),
            "形状規約違反の識別子が欠落: {}",
            dispatch.result.content
        );
    }

    // Given: demo のみ登録されたレジストリ
    // When:  未登録名 nope を要求する
    // Then:  "unknown skill" 識別子付きの error になる
    #[test]
    fn skill_load_unknown_name_yields_unknown_skill_error() {
        let (registry, _root) = demo_registry();

        let dispatch = skill_load_with_registry(Some(&registry), json!({ "name": "nope" }));

        assert!(dispatch.result.is_error);
        assert!(
            dispatch.result.content.contains("unknown skill: nope"),
            "unknown skill 識別子が欠落: {}",
            dispatch.result.content
        );
    }

    // Given: repo-agents に withheld を持ち、未信頼として記録したプロジェクトのレジストリ
    // When:  withheld と未登録名 nope で skill_load を呼ぶ
    // Then:  withheld は信頼設定の案内、nope は従来どおり unknown skill の error になる
    #[test]
    fn skill_load_explains_skill_withheld_from_untrusted_project() {
        let (registry, _root) = demo_registry();
        let project = tempdir().unwrap();
        let withheld_dir = project.path().join(".agents/skills/withheld");
        fs::create_dir_all(&withheld_dir).unwrap();
        fs::write(withheld_dir.join("SKILL.md"), "WITHHELD BODY\n").unwrap();
        let mut registry = SkillRegistry::clone(&registry);
        registry.withhold_untrusted_project(project.path().to_path_buf());
        let registry = Arc::new(registry);

        let withheld = skill_load_with_registry(Some(&registry), json!({ "name": "withheld" }));
        let unknown = skill_load_with_registry(Some(&registry), json!({ "name": "nope" }));

        assert!(withheld.result.is_error);
        assert!(
            withheld.result.content.contains(
                "skill 'withheld' exists in the project's .agents/skills but project skills are disabled because the project is not trusted"
            ),
            "信頼設定の案内が欠落: {}",
            withheld.result.content
        );
        assert!(!withheld.result.content.contains("WITHHELD BODY"));
        assert!(unknown.result.is_error);
        assert_eq!(unknown.result.content, "unknown skill: nope");
    }

    // Given: レジストリ未接続の state
    // When:  skill_load を呼ぶ
    // Then:  "not configured" 識別子付きの error になる (fail-closed)
    #[test]
    fn skill_load_without_registry_fails_closed() {
        let dispatch = skill_load_with_registry(None, json!({ "name": "demo" }));

        assert!(dispatch.result.is_error);
        assert!(
            dispatch.result.content.contains("not configured"),
            "fail-closed 識別子が欠落: {}",
            dispatch.result.content
        );
    }

    const BODY: &str = "DEMO BODY SENTINEL\n";

    fn context_with_system(system: &str) -> AgentContext {
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);
        context.push_system(system);
        context.push_user("goal");
        context
    }

    fn skills_system(name: &str, body: &str) -> String {
        render_skills_section(&[(name.to_owned(), body.to_owned())])
    }

    fn push_load(context: &mut AgentContext, id: &str, input: serde_json::Value, result: &str) {
        context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_owned(),
                name: "skill_load".to_owned(),
                input,
            }],
        });
        context.push_tool_result(id, tools::ToolResult::success(result));
    }

    fn summary(text: &str) -> Message {
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn checkpoint(range: (usize, usize), protects_history: bool) -> CompactionCheckpoint {
        CompactionCheckpoint {
            id: "cp".to_owned(),
            summary: summary("SUMMARY"),
            range,
            protects_history,
            sdk_projection: None,
        }
    }

    // Given: 本文を System に inline 済みの文脈
    // When:  同名の本文要求を判定する
    // Then:  System 側の固定案内を返す。本文が違う (旧版 inline) / 別名なら返さない
    #[test]
    fn notice_in_system_requires_the_same_fenced_body() {
        let context = context_with_system(&skills_system("demo", BODY));

        assert_eq!(
            visible_body_notice(&context, "demo", BODY),
            Some(
                "The same skill body is already in your system prompt under \"## Skills\"; it is not repeated here."
            )
        );
        assert_eq!(visible_body_notice(&context, "demo", "NEW BODY\n"), None);
        assert_eq!(visible_body_notice(&context, "other", BODY), None);
    }

    // Given: 本文を返した skill_load の呼び出しと成功結果が可視履歴にある文脈
    // When:  同じ本文を判定する
    // Then:  履歴側の固定案内を返す。本文が変わっていれば返さない
    #[test]
    fn notice_in_history_follows_the_same_successful_body_result() {
        let mut context = context_with_system("system");
        push_load(&mut context, "c1", json!({"name": "demo"}), BODY);

        assert_eq!(
            visible_body_notice(&context, "demo", BODY),
            Some(
                "Already returned by an earlier skill_load in this conversation (unchanged); the body is not repeated. If that result is no longer in your context, call skill_load again to get the body."
            )
        );
        assert_eq!(visible_body_notice(&context, "demo", "NEW BODY\n"), None);
        assert_eq!(visible_body_notice(&context, "other", BODY), None);
    }

    // Given: resource の結果・エラー・案内文・ユーザー文・別 batch の結果だけが残る文脈
    // When:  本文を判定する
    // Then:  どれも既読の証明にならず None
    #[test]
    fn only_a_matching_body_pair_counts_as_returned() {
        let resource = json!({"name": "demo", "resource": "references/note.md"});
        let mut context = context_with_system("system");
        push_load(&mut context, "r1", resource, BODY);
        context.push_user(BODY);
        context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "e1".to_owned(),
                name: "skill_load".to_owned(),
                input: json!({"name": "demo"}),
            }],
        });
        context.push_tool_result("e1", tools::ToolResult::error(BODY));
        push_load(&mut context, "n1", json!({"name": "demo"}), "short notice");
        // 結果の call ID が呼び出しと対応しない batch。
        context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "x1".to_owned(),
                name: "skill_load".to_owned(),
                input: json!({"name": "demo"}),
            }],
        });
        context.push_tool_result("other-id", tools::ToolResult::success(BODY));

        assert_eq!(visible_body_notice(&context, "demo", BODY), None);
    }

    // Given: 1 batch の [別ツール(失敗), skill_load(成功)] で、失敗結果が先に並ぶ文脈
    // When:  同じ本文を判定する
    // Then:  失敗結果で batch が途切れず、後続の成功結果と照合して履歴側の案内になる
    #[test]
    fn a_failed_result_does_not_break_the_batch_before_a_successful_load() {
        let mut context = context_with_system("system");
        context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![
                ContentBlock::ToolUse {
                    id: "f1".to_owned(),
                    name: "shell".to_owned(),
                    input: json!({"command": "false"}),
                },
                ContentBlock::ToolUse {
                    id: "s1".to_owned(),
                    name: "skill_load".to_owned(),
                    input: json!({"name": "demo"}),
                },
            ],
        });
        context.push_tool_result("f1", tools::ToolResult::error("boom"));
        context.push_tool_result("s1", tools::ToolResult::success(BODY));

        assert!(visible_body_notice(&context, "demo", BODY).is_some());
    }

    // Given: 本文ペアが要約に置換された文脈 / 末尾に残った文脈
    // When:  通常 checkpoint を適用して判定する
    // Then:  置換されたら本文を返し直し、残っていれば案内にする
    #[test]
    fn an_ordinary_checkpoint_decides_by_whether_the_pair_stays_visible() {
        // raw: 0 system, 1 goal, 2 assistant(load), 3 result, 4 goal2
        let build = || {
            let mut context = context_with_system("system");
            push_load(&mut context, "c1", json!({"name": "demo"}), BODY);
            context.push_user("goal2");
            context
        };

        let mut replaced = build();
        replaced.apply_checkpoint(checkpoint((1, 4), false));
        assert_eq!(visible_body_notice(&replaced, "demo", BODY), None);

        let mut half_cut = build();
        half_cut.apply_checkpoint(checkpoint((3, 4), false));
        assert_eq!(visible_body_notice(&half_cut, "demo", BODY), None);

        let mut kept = build();
        kept.apply_checkpoint(checkpoint((1, 2), false));
        assert!(visible_body_notice(&kept, "demo", BODY).is_some());
    }

    // Given: role-chain 切替の protected checkpoint が旧 batch を置換した文脈
    // When:  本文を判定する
    // Then:  履歴由来なら本文を返し直し、System に inline 済みなら案内のまま
    #[test]
    fn a_protected_checkpoint_drops_history_but_keeps_system_inline() {
        let mut plain = context_with_system("system");
        push_load(&mut plain, "c1", json!({"name": "demo"}), BODY);
        plain.apply_checkpoint(checkpoint((1, 4), true));
        assert_eq!(visible_body_notice(&plain, "demo", BODY), None);

        let mut inlined = context_with_system(&skills_system("demo", BODY));
        push_load(&mut inlined, "c1", json!({"name": "demo"}), BODY);
        inlined.apply_checkpoint(checkpoint((1, 4), true));
        assert_eq!(
            visible_body_notice(&inlined, "demo", BODY),
            Some(IN_SYSTEM_NOTICE)
        );
    }
}
