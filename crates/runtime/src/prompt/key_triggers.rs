//! keyTriggers セクションのレンダラ (issue #49 / AC9)。
//!
//! ロールとセクションの対応表 (トリガー一覧) を決定論的にレンダリングする。
//! 入力の順序に依存しないよう、名前のバイト列順で安定ソートし、同名は
//! 先勝ちで重複排除する。

use std::borrow::Cow;

use crate::compose::FrozenImageTargets;

/// keyTriggers の 1 エントリ。セクション名とその説明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerSource {
    /// セクション名 (ソート・重複排除のキー)。
    pub name: String,
    /// セクションの説明。
    pub description: String,
}

/// keyTriggers ブロックの固定ヘッダ。
const KEY_TRIGGERS_HEADER: &str = "### keyTriggers\n\n";

/// keyTriggers ブロックの固定フッタ。
const KEY_TRIGGERS_FOOTER: &str =
    "\n\n該当するトリガーが存在する場合のみ、対応するセクションを参照すること。";

/// 空集合のときの固定本文。
const KEY_TRIGGERS_EMPTY_BODY: &str = "(該当なし)";

/// keyTriggers ブロックをレンダリングする純粋関数。
///
/// - 名前のバイト列順で安定ソートする。
/// - 同名のエントリは先に現れた description を優先して重複排除する。
/// - ヘッダ・フッタは固定で、空集合でも有効なブロックを返す。
pub fn render_key_triggers(sources: &[TriggerSource]) -> String {
    let mut sorted: Vec<&TriggerSource> = sources.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    sorted.dedup_by(|a, b| a.name == b.name);

    let mut rendered = String::from(KEY_TRIGGERS_HEADER);
    if sorted.is_empty() {
        rendered.push_str(KEY_TRIGGERS_EMPTY_BODY);
    } else {
        for source in &sorted {
            rendered.push_str("- ");
            rendered.push_str(&source.name);
            rendered.push_str(": ");
            rendered.push_str(&source.description);
            rendered.push('\n');
        }
    }
    rendered.push_str(KEY_TRIGGERS_FOOTER);
    rendered
}

/// delegate できるロール (`config::agent_roles::delegable_roles`。root 専用の
/// Orchestrator は含まない、ADR 0044 §2) からデフォルトの keyTriggers を構築する。
///
/// 各エントリはロール名と担当目的だけを持ち、ツール定義は含めない。
pub fn default_role_triggers() -> Vec<TriggerSource> {
    config::agent_roles::delegable_roles()
        .map(|entry| {
            let role = agents::Role::from_config_key(entry.key)
                .expect("delegable roles are agents::Role keys");
            TriggerSource {
                name: role.name().to_owned(),
                description: role_purpose(role).to_owned(),
            }
        })
        .collect()
}

/// `triggers` without the default trigger of a role that `hidden` takes out of `delegate`.
/// A trigger an agent or skill contributes under the same name stays.
pub(crate) fn offered_triggers<'a>(
    triggers: &'a [TriggerSource],
    hidden: &FrozenImageTargets,
) -> Cow<'a, [TriggerSource]> {
    if !hidden.multimodal_looker {
        return Cow::Borrowed(triggers);
    }
    let role = agents::Role::MultimodalLooker;
    let (name, description) = (role.name(), role_purpose(role));
    Cow::Owned(
        triggers
            .iter()
            .filter(|source| source.name != name || source.description != description)
            .cloned()
            .collect(),
    )
}

/// Role の用途・起用条件を示す。ツールの仕様と可用性は各 ToolSpec に任せる。
/// Orchestrator は root 専用で起用先ではないため、用途を持たない。
fn role_purpose(role: agents::Role) -> &'static str {
    match role {
        agents::Role::Orchestrator => unreachable!("Orchestrator is never a keyTrigger target"),
        agents::Role::Explorer => {
            "ローカルのコードや資料の事実確認・影響範囲の特定が必要なときに使う。調査と根拠の報告を担当し、実装は Worker、調査結果からの詳細計画は Planner に任せる"
        }
        agents::Role::Worker => {
            "具体的な変更・実装とその検証が必要なときに使う。ローカル調査だけなら Explorer、複数担当にまたがる計画なら Planner を選ぶ"
        }
        agents::Role::Reviewer => {
            "実装結果や実行前の計画を、作成者から独立して仕様・受け入れ条件と照合するときに使う。問題点と合否を報告し、修正実装は Worker に任せる。判断前の相談は Advisor の担当であり、最終独立レビューは相談した Advisor とは別 context で行う"
        }
        agents::Role::WebResearcher => {
            "ローカル資料では足りず、外部の仕様・最新情報を Web で確認するときに使う。出典付きで報告し、ローカルのコード調査は Explorer に任せる"
        }
        agents::Role::Planner => {
            "複数担当にまたがる実装で、依存順序・担当境界・統合時の受け入れ条件の設計が必要なときに使う。Worker からの handoff_to_lane 後も、引き継ぎの計画案を検証・補完して実装可能な詳細計画にする。範囲と完了条件が明確な局所修正・定型作業や、権限・環境問題だけの昇格では省略できる"
        }
        agents::Role::Advisor => {
            "一歩引いた判断が必要なときのみ使う。固定工程ではない。同じ must 指摘が再レビューでも残る・Worker と Reviewer の見解が食い違うとき（同じ修正を再委譲する前）、最終レビューの R2 不合格後（同じ must か別の must かを問わず、次の修正を発注する前）、子の質問が仕様では決まらない技術判断で自分で決める根拠が足りないとき、集めた証拠で原因の仮説を絞りきれないときに使う。権限やユーザーの意図の確認には使わず、ユーザーに聞く。実装は Worker、受入判定（合否）は Reviewer、詳細実行計画は Planner を選ぶ"
        }
        agents::Role::MultimodalLooker => {
            "画像・PDF・スクリーンショットなどの視覚情報を読み解く必要があるときに使う。内容の解釈を担当し、コードの変更は Worker に任せる"
        }
        agents::Role::Evaluator => {
            "agent の振る舞いや構成（model・prompt・生成設定）についての相談に使う。記録済みの thread を調べて原因の仮説と差し替える role の候補を示し、評価を起動して（起動に承認は要らず、費用の見込みは会話で伝える）report を要約し、採用した構成をユーザーの承認のもとで設定に反映する。コードの実装は行わない"
        }
    }
}

/// assembly 時点で利用可能な agent の metadata。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableAgent {
    pub name: String,
    pub description: String,
}

/// assembly 時点で利用可能な skill の metadata。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableSkill {
    pub name: String,
    pub description: String,
}

/// available agents / skills metadata から keyTriggers 用 TriggerSource を生成する。
///
/// 両 source を横断して name で重複排除し (同一 name が agents と skills に現れた場合は
/// agent 側を優先)、name の昇順で安定順序化する。空集合でも有効 (空 Vec を返す)。
pub fn triggers_from_availability(
    agents: &[AvailableAgent],
    skills: &[AvailableSkill],
) -> Vec<TriggerSource> {
    let mut sources: Vec<TriggerSource> = agents
        .iter()
        .map(|entry| TriggerSource {
            name: entry.name.clone(),
            description: entry.description.clone(),
        })
        .chain(skills.iter().map(|entry| TriggerSource {
            name: entry.name.clone(),
            description: entry.description.clone(),
        }))
        .collect();
    sources.sort_by(|a, b| a.name.cmp(&b.name));
    sources.dedup_by(|a, b| a.name == b.name);
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, description: &str) -> TriggerSource {
        TriggerSource {
            name: name.to_owned(),
            description: description.to_owned(),
        }
    }

    // Given: 名前順がバラバラのトリガー集合
    // When: render_key_triggers する
    // Then: 名前のバイト列順にソートされた箇条書きになる
    #[test]
    fn key_triggers_render_sorted_by_name() {
        let rendered = render_key_triggers(&[
            source("Worker", "worker-desc"),
            source("Orchestrator", "orchestrator-desc"),
            source("Explorer", "explorer-desc"),
        ]);

        let orchestrator = rendered
            .find("- Orchestrator:")
            .expect("Orchestrator 行があるはずです");
        let explorer = rendered
            .find("- Explorer:")
            .expect("Explorer 行があるはずです");
        let worker = rendered.find("- Worker:").expect("Worker 行があるはずです");
        assert!(explorer < orchestrator && orchestrator < worker);
    }

    // Given: 同名のトリガーが重複して含まれる
    // When: render_key_triggers する
    // Then: 先頭の description が優先され 1 行にまとめられる
    #[test]
    fn key_triggers_dedup_duplicate_names() {
        let rendered = render_key_triggers(&[
            source("Worker", "first-description"),
            source("Worker", "second-description"),
        ]);

        let count = rendered
            .lines()
            .filter(|l| l.starts_with("- Worker:"))
            .count();
        assert_eq!(count, 1);
        assert!(rendered.contains("- Worker: first-description"));
        assert!(!rendered.contains("second-description"));
    }

    #[test]
    fn hiding_the_looker_drops_only_its_default_trigger() {
        let mut triggers = default_role_triggers();
        triggers.push(source("reviewing-skill", "skill-desc"));
        let looker = agents::Role::MultimodalLooker.name();
        triggers.push(source(looker, "agent-desc"));

        let shown = offered_triggers(&triggers, &FrozenImageTargets::default());
        assert_eq!(shown.as_ref(), triggers.as_slice());

        let visual_only = FrozenImageTargets {
            multimodal_looker: false,
            worker_visual: true,
        };
        assert_eq!(
            offered_triggers(&triggers, &visual_only).as_ref(),
            triggers.as_slice()
        );

        let hidden = offered_triggers(
            &triggers,
            &FrozenImageTargets {
                multimodal_looker: true,
                worker_visual: false,
            },
        );
        let mut expected = triggers.clone();
        expected.retain(|entry| entry.name != looker || entry.description == "agent-desc");
        assert_eq!(expected.len(), triggers.len() - 1);
        assert_eq!(hidden.as_ref(), expected.as_slice());
    }

    // Given: 空のトリガー集合
    // When: render_key_triggers する
    // Then: ヘッダと (該当なし) 行を含む有効なブロックになる
    #[test]
    fn key_triggers_empty_set_renders_valid_block() {
        let rendered = render_key_triggers(&[]);

        assert!(rendered.starts_with("### keyTriggers"));
        assert!(rendered.contains("(該当なし)"));
        assert!(!rendered.lines().any(|l| l.starts_with("- ")));
    }

    // Given: 同一のトリガー集合
    // When: render_key_triggers を 2 回呼ぶ
    // Then: 出力はバイト単位で同一になる
    #[test]
    fn key_triggers_render_is_deterministic_for_same_input() {
        let sources = vec![
            source("Orchestrator", "orchestrator-desc"),
            source("Worker", "worker-desc"),
        ];

        assert_eq!(render_key_triggers(&sources), render_key_triggers(&sources));
    }

    #[test]
    fn default_key_triggers_bytes_are_locked() {
        crate::golden::assert_golden(
            "key_triggers_default.md",
            &render_key_triggers(&default_role_triggers()),
        );
    }

    // Given: delegate できる 8 ロール (Orchestrator は root 専用)
    // When: default_role_triggers を構築する
    // Then: Orchestrator を除く全ロール分のエントリがツール一覧なしの用途説明で固定順に並ぶ
    #[test]
    fn default_role_triggers_lists_fixed_roles_with_purposes() {
        let triggers = default_role_triggers();

        let names: Vec<&str> = triggers.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Explorer",
                "Worker",
                "Reviewer",
                "WebResearcher",
                "Planner",
                "Advisor",
                "MultimodalLooker",
                "Evaluator"
            ]
        );
        for trigger in &triggers {
            assert!(!trigger.description.is_empty());
            assert!(!trigger.description.contains("許可ツール"));
            assert!(!trigger.description.contains("ネットワーク:"));
        }
    }

    fn agent(name: &str, description: &str) -> AvailableAgent {
        AvailableAgent {
            name: name.to_owned(),
            description: description.to_owned(),
        }
    }

    fn skill(name: &str, description: &str) -> AvailableSkill {
        AvailableSkill {
            name: name.to_owned(),
            description: description.to_owned(),
        }
    }

    // Given: 名前順がバラバラの agents と skills
    // When: triggers_from_availability する
    // Then: name の昇順にマージされ、description も対応付けられる
    #[test]
    fn triggers_from_availability_merges_agents_and_skills_sorted() {
        let agents = [agent("zeta", "zeta-desc"), agent("alpha", "alpha-desc")];
        let skills = [skill("beta", "beta-desc")];

        let triggers = triggers_from_availability(&agents, &skills);

        let names: Vec<&str> = triggers.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "zeta"]);
        let descriptions: Vec<&str> = triggers.iter().map(|t| t.description.as_str()).collect();
        assert_eq!(descriptions, vec!["alpha-desc", "beta-desc", "zeta-desc"]);
    }

    // Given: 同一 name が agents と skills の両方に現れる
    // When: triggers_from_availability する
    // Then: 1 エントリにまとめられ、description は agent 側が優先される
    #[test]
    fn triggers_from_availability_dedups_across_agents_and_skills() {
        let agents = [agent("quick", "agent-desc")];
        let skills = [skill("quick", "skill-desc"), skill("other", "other-desc")];

        let triggers = triggers_from_availability(&agents, &skills);

        let quick: Vec<&TriggerSource> = triggers.iter().filter(|t| t.name == "quick").collect();
        assert_eq!(quick.len(), 1);
        assert_eq!(quick[0].description, "agent-desc");
        assert!(triggers.iter().any(|t| t.name == "other"));
    }

    // Given: 空の agents と skills
    // When: triggers_from_availability して既存レンダラに渡す
    // Then: 空 Vec が返り、レンダラは既存の (該当なし) 空状態ブロックを出す
    #[test]
    fn triggers_from_availability_empty_inputs_yield_empty_and_renderer_stays_valid() {
        let triggers = triggers_from_availability(&[], &[]);

        assert!(triggers.is_empty());

        let rendered = render_key_triggers(&triggers);
        assert!(rendered.starts_with("### keyTriggers"));
        assert!(rendered.contains("(該当なし)"));
        assert!(!rendered.lines().any(|l| l.starts_with("- ")));
    }

    // Given: 同一要素を異なる入力順で与える
    // When: triggers_from_availability を繰り返し・順序を変えて呼ぶ
    // Then: 呼び出しごとに同一出力で、入力順が違っても構造的に同一になる
    #[test]
    fn triggers_from_availability_is_deterministic() {
        let first = triggers_from_availability(
            &[agent("b", "b-desc"), agent("a", "a-desc")],
            &[skill("c", "c-desc"), skill("d", "d-desc")],
        );
        let repeated = triggers_from_availability(
            &[agent("b", "b-desc"), agent("a", "a-desc")],
            &[skill("c", "c-desc"), skill("d", "d-desc")],
        );
        assert_eq!(first, repeated);

        let scrambled = triggers_from_availability(
            &[agent("a", "a-desc"), agent("b", "b-desc")],
            &[skill("d", "d-desc"), skill("c", "c-desc")],
        );
        assert_eq!(first, scrambled);
    }
}
