//! v0.2 エージェントロールの定義 (ADR 0002)。
//!
//! 各ロールは personality ではなく capability boundary として定義される。

use crate::capability::RoleCapabilities;
use serde::{Deserialize, Serialize};

/// Agent browser tools (ADR 0034), granted wherever a role may browse the Web.
pub const BROWSER_TOOLS: [&str; 19] = [
    "browser_navigate",
    "browser_navigate_back",
    "browser_navigate_forward",
    "browser_snapshot",
    "browser_click",
    "browser_click_at",
    "browser_hover",
    "browser_type",
    "browser_select_option",
    "browser_upload_file",
    "browser_press_key",
    "browser_scroll",
    "browser_wait_for",
    "browser_handle_dialog",
    "browser_tabs",
    "browser_switch_tab",
    "browser_close_tab",
    "browser_screenshot",
    "browser_close",
];

/// Tools every role is granted unless its entry in [`Role::capabilities`] withholds some.
pub const COMMON_TOOLS: [&str; 9] = [
    "working_note_write",
    "working_note_read",
    "history_read",
    "thread_search",
    "thread_grep",
    "thread_read",
    "ask_user",
    "user_answers",
    "wait",
];

/// The Evaluator's evaluation tools (ADR 0036 §1), provided by the host process.
pub const EVALUATOR_TOOLS: [&str; 7] = [
    "eval_list_threads",
    "eval_inspect_thread",
    "eval_save_sample",
    "eval_remove_sample",
    "eval_start",
    "eval_report",
    "eval_apply_config",
];

/// v0.2 のエージェントロール (ADR 0002 の capability boundary)。
///
/// # 境界の一覧
///
/// | Role | ツール | 委譲 |
/// |---|---|---|
/// | Orchestrator | 委譲・調査・skill_load・AgentRun 間メッセージ系 + web_fetch (mutation tool なし) | 可 |
/// | Explorer | read / grep / code_symbols / run_js | 不可 |
/// | Worker | read / write / edit / apply_patch / grep / shell / git_diff / skill_load / run_js + AgentRun 間メッセージ系 | 不可 |
/// | Reviewer | read / grep / shell / git_diff / run_js | 不可 |
/// | Advisor | read / grep / git_diff / run_js | 不可 |
/// | WebResearcher | read / grep / code_symbols / web_search / web_fetch / browser_* / run_js | 不可 |
/// | Evaluator | read / grep / eval_* | 不可 |
///
/// # 設計上の決定
///
/// - Reviewer のツールセットはワークスペースの決定であり、intents では未定義。
///   shell は差分・ログの確認と対象を絞ったテスト実行のためで、write / edit /
///   apply_patch は持たない。shell を持つため allowed directories は読み書きになる。
///   ファイルを変更しない運用は Reviewer の指示で求める。
/// - Orchestrator は root 専用で、delegate の対象にならない (ADR 0044 §2)。
/// - web_search は WebResearcher 専用であり、Orchestrator は web_fetch のみを持つ。
/// - apply_patch はファイルを書き換えるため、edit / write と同じく Worker だけが持つ。
/// - run_js (ADR 0039) は Orchestrator / Evaluator / MultimodalLooker 以外が持つ。
///   コードから呼べるツールはそのロールが許可されたものに限られるため、読み取りの
///   ロールでは読み取りだけになる。設定 `[tools.run_js]` が有効なときだけモデルに見せる。
/// - 表のツールに加え、全ロール共通で working_note_* / history_read / thread_* /
///   ask_user / user_answers / wait を持つ ([`COMMON_TOOLS`])。ただし Explorer と
///   WebResearcher は ask_user だけを持つ。最終返信で報告するだけの読み取り専用ロールで、
///   待つ対象 (子 run・shell・lane) も、ノートも、履歴の参照も要らないため、毎リクエストの
///   ツール定義 (共通 9 tool 約 13K tokens のうち 8 tool 分) を削る。質問は ask_user で
///   親に届き、親が answer_subagent_question で答えれば同じ子 run が続行する。
///
/// # ロール追加時の配線
///
/// 1. この enum と名前の変換に variant を追加する。
/// 2. [`Role::capabilities`] に対応する arm を 1 つ追加する
///    (網羅的 match によりコンパイラが追加を強制する)。
/// 3. delegate の解析・schema、設定バインディング、基準プロンプト・catalog、
///    GUI のロール選択へ登録する。
///
/// Registering the role in `config::agent_roles::ROLES` lists it in the delegate
/// targets, keyTriggers, the settings view and setup; the per-role matches behind
/// those lists still need their own arm.
///
/// ツール権限の強制は [`RoleCapabilities`] を消費する共通の仕組みであり、
/// ロールごとの強制ロジックを追加する必要はない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// 調整役。委譲のみを行い、mutation tool を持たない。
    Orchestrator,
    /// 調査役。読み取り専用。
    Explorer,
    /// 実装役。ワークスペースの read-write を持つ。
    Worker,
    /// レビュー役。生成と独立したレビューを行う。
    Reviewer,
    /// 外部情報の調査役。read / grep / web_search / web_fetch を持つ。
    WebResearcher,
    Planner,
    /// 判断前の設計案・原因仮説を比較し助言する相談役。合否判定は Reviewer。
    #[serde(alias = "Oracle", alias = "oracle")]
    Advisor,
    MultimodalLooker,
    /// agent の振る舞いや構成の相談役。thread を調べ、評価を起動して採用した構成を反映する (ADR 0036)。
    Evaluator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRole {
    pub name: String,
}

impl std::fmt::Display for UnknownRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown role: {}", self.name)
    }
}

impl std::error::Error for UnknownRole {}

impl Role {
    pub fn from_name(name: &str) -> Result<Self, UnknownRole> {
        match name {
            "Orchestrator" => Ok(Self::Orchestrator),
            "Explorer" => Ok(Self::Explorer),
            "Worker" => Ok(Self::Worker),
            "Reviewer" => Ok(Self::Reviewer),
            "WebResearcher" => Ok(Self::WebResearcher),
            "Planner" => Ok(Self::Planner),
            "Advisor" | "advisor" | "Oracle" | "oracle" => Ok(Self::Advisor),
            "MultimodalLooker" => Ok(Self::MultimodalLooker),
            "Evaluator" => Ok(Self::Evaluator),
            _ => Err(UnknownRole {
                name: name.to_owned(),
            }),
        }
    }

    /// ロール名識別子。
    pub const fn name(&self) -> &'static str {
        match self {
            Role::Orchestrator => "Orchestrator",
            Role::Explorer => "Explorer",
            Role::Worker => "Worker",
            Role::Reviewer => "Reviewer",
            Role::WebResearcher => "WebResearcher",
            Role::Planner => "Planner",
            Role::Advisor => "Advisor",
            Role::MultimodalLooker => "MultimodalLooker",
            Role::Evaluator => "Evaluator",
        }
    }

    /// Every role, in the order of the enum.
    pub const ALL: [Role; 9] = [
        Role::Orchestrator,
        Role::Explorer,
        Role::Worker,
        Role::Reviewer,
        Role::WebResearcher,
        Role::Planner,
        Role::Advisor,
        Role::MultimodalLooker,
        Role::Evaluator,
    ];

    /// The role whose [`Role::config_key`] is `key`.
    pub fn from_config_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.config_key() == key)
    }

    /// The key of this role in `agents.<role>` and in `tools.run_js.scopes`.
    pub const fn config_key(&self) -> &'static str {
        match self {
            Role::Orchestrator => "orchestrator",
            Role::Explorer => "explorer",
            Role::Worker => "worker",
            Role::Reviewer => "reviewer",
            Role::WebResearcher => "web_researcher",
            Role::Planner => "planner",
            Role::Advisor => "advisor",
            Role::MultimodalLooker => "multimodal_looker",
            Role::Evaluator => "evaluator",
        }
    }

    /// ADR 0002 のケイパビリティ行列を返す。
    pub fn capabilities(&self) -> RoleCapabilities {
        let mut capabilities = match self {
            Role::Orchestrator => RoleCapabilities::new(
                [
                    "delegate",
                    "send_message",
                    "skill_load",
                    "send",
                    "inbox",
                    "wait",
                    "run_output",
                    "cancel",
                    "list_agents",
                    "inspect_agent",
                    "subagent_questions",
                    "answer_subagent_question",
                    "read",
                    "grep",
                    "code_symbols",
                    "git_diff",
                    "compact",
                    "finish",
                    "web_fetch",
                ],
                true,
            ),
            Role::Explorer => {
                RoleCapabilities::new(["read", "grep", "code_symbols", "run_js"], false)
            }
            Role::Worker => RoleCapabilities::new(
                [
                    "read",
                    "edit",
                    "write",
                    "apply_patch",
                    "grep",
                    "code_symbols",
                    "shell",
                    "skill_load",
                    "git_diff",
                    "send",
                    "inbox",
                    "handoff_to_lane",
                    "run_js",
                ],
                false,
            ),
            Role::Reviewer => RoleCapabilities::new(
                [
                    "read",
                    "grep",
                    "code_symbols",
                    "shell",
                    "git_diff",
                    "run_js",
                ],
                false,
            ),
            Role::WebResearcher => RoleCapabilities::new(
                [
                    "read",
                    "grep",
                    "code_symbols",
                    "web_search",
                    "web_fetch",
                    "run_js",
                ]
                .into_iter()
                .chain(BROWSER_TOOLS),
                false,
            ),
            Role::Planner => RoleCapabilities::new(
                [
                    "read",
                    "grep",
                    "code_symbols",
                    "git_diff",
                    "skill_load",
                    "web_fetch",
                    "run_js",
                ],
                false,
            ),
            Role::Advisor => RoleCapabilities::new(
                ["read", "grep", "code_symbols", "git_diff", "run_js"],
                false,
            ),
            Role::MultimodalLooker => RoleCapabilities::new(["read"], false),
            Role::Evaluator => RoleCapabilities::new(
                ["read", "grep", "code_symbols"]
                    .into_iter()
                    .chain(EVALUATOR_TOOLS),
                false,
            ),
        };
        // Explorer and WebResearcher are one-shot, read-only investigators that report in
        // their final reply. They own no children, shells or lanes to `wait` on, keep no
        // notes and read no thread history, so only `ask_user` stays: it lets them put a
        // question to their parent, whose answer is delivered to them automatically.
        let common: &[&str] = if matches!(self, Role::Explorer | Role::WebResearcher) {
            &["ask_user"]
        } else {
            &COMMON_TOOLS
        };
        capabilities
            .allowed_tools
            .extend(common.iter().map(|tool| (*tool).to_owned()));
        capabilities
    }

    /// The common tools this role is not granted. A build that withholds one from a role
    /// that used to get it removes it from that role's saved conversations on restart.
    pub fn withheld_common_tools(&self) -> std::collections::BTreeSet<String> {
        let granted = self.capabilities().allowed_tools;
        COMMON_TOOLS
            .iter()
            .filter(|tool| !granted.contains(**tool))
            .map(|tool| (*tool).to_owned())
            .collect()
    }
}
