//! プリセットストア (同梱プリセットとユーザー上書きの 2 層解決) を提供します。

use std::io::Read;
use std::path::Path;

use crate::ConfigError;

/// プリセットファイルのサイズ上限 (64 KiB)。
pub(crate) const MAX_PRESET_BYTES: u64 = 64 * 1024;

/// 同梱プリセット (名前 → 本文)。include_str! によりバイナリへ埋め込む。
const BUNDLED: &[(&str, &str)] = &[
    (
        "role-webresearcher",
        include_str!("../assets/presets/role-webresearcher.md"),
    ),
    (
        "role-planner",
        include_str!("../assets/presets/role-planner.md"),
    ),
    (
        "role-advisor",
        include_str!("../assets/presets/role-advisor.md"),
    ),
    (
        "role-multimodallooker",
        include_str!("../assets/presets/role-multimodallooker.md"),
    ),
    (
        "role-evaluator",
        include_str!("../assets/presets/role-evaluator.md"),
    ),
    (
        "role-orchestrator",
        include_str!("../assets/presets/role-orchestrator.md"),
    ),
    (
        "role-explorer",
        include_str!("../assets/presets/role-explorer.md"),
    ),
    (
        "role-worker",
        include_str!("../assets/presets/role-worker.md"),
    ),
    (
        "role-worker-deepseek-v4p1-flash",
        include_str!("../assets/presets/role-worker-deepseek-v4p1-flash.md"),
    ),
    (
        "role-reviewer",
        include_str!("../assets/presets/role-reviewer.md"),
    ),
    (
        "role-reviewer-gpt",
        include_str!("../assets/presets/role-reviewer-gpt.md"),
    ),
    (
        "family-claude",
        include_str!("../assets/presets/family-claude.md"),
    ),
    (
        "family-openai-reasoning",
        include_str!("../assets/presets/family-openai-reasoning.md"),
    ),
    (
        "family-gpt",
        include_str!("../assets/presets/family-gpt.md"),
    ),
    (
        "family-gemini",
        include_str!("../assets/presets/family-gemini.md"),
    ),
    (
        "family-kimi",
        include_str!("../assets/presets/family-kimi.md"),
    ),
    (
        "family-generic",
        include_str!("../assets/presets/family-generic.md"),
    ),
];

/// 同梱プリセットとユーザー上書きを 2 層で解決するストア。
pub struct PresetStore;

impl PresetStore {
    /// プリセット名から本文を解決する。
    ///
    /// `user_presets_dir` に `<name>.md` が存在すればそれを優先し、無ければ
    /// 同梱プリセットを返す。この関数は決してファイルを書き込まない。
    ///
    /// # Errors
    /// 名前が `[a-z0-9-]{1,64}` 外なら [`ConfigError::PresetNameInvalid`]、
    /// ユーザーファイルが 64 KiB 超なら [`ConfigError::PresetTooLarge`]、
    /// UTF-8 で読めなければ [`ConfigError::PresetNotUtf8`]、
    /// どちらにも存在しなければ [`ConfigError::PresetNotFound`] を返す。
    pub fn resolve(name: &str, user_presets_dir: Option<&Path>) -> Result<String, ConfigError> {
        Self::resolve_with_origin(name, user_presets_dir).map(|(body, _)| body)
    }

    /// Resolve body and provenance together, without a second filesystem lookup.
    pub fn resolve_with_origin(
        name: &str,
        user_presets_dir: Option<&Path>,
    ) -> Result<(String, PresetOrigin), ConfigError> {
        validate_name(name)?;
        if let Some(dir) = user_presets_dir {
            let path = dir.join(format!("{name}.md"));
            if path.is_file() {
                return read_user_file(&path).map(|body| (body, PresetOrigin::User(path)));
            }
        }
        bundled(name)
            .map(|body| (body.to_owned(), PresetOrigin::Bundled))
            .ok_or_else(|| ConfigError::PresetNotFound {
                name: name.to_string(),
            })
    }
}

/// [`PresetStore::resolve`] が本文を読み込む層。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetOrigin {
    /// `<user_presets_dir>/<name>.md` のユーザー上書き。
    User(std::path::PathBuf),
    /// バイナリに同梱されたプリセット。
    Bundled,
}

impl PresetStore {
    /// [`PresetStore::resolve`] と同じ優先順位で、本文の解決元を返す。
    ///
    /// 名前が不正、またはどちらにも存在しなければ `None` を返す。
    pub fn origin(name: &str, user_presets_dir: Option<&Path>) -> Option<PresetOrigin> {
        validate_name(name).ok()?;
        if let Some(dir) = user_presets_dir {
            let path = dir.join(format!("{name}.md"));
            if path.is_file() {
                return Some(PresetOrigin::User(path));
            }
        }
        bundled(name).map(|_| PresetOrigin::Bundled)
    }
}

/// ユーザー上書きファイルを検査して読み込む。
fn read_user_file(path: &Path) -> Result<String, ConfigError> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size > MAX_PRESET_BYTES {
        return Err(ConfigError::PresetTooLarge {
            path: path.to_path_buf(),
            size,
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_PRESET_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PRESET_BYTES {
        return Err(ConfigError::PresetTooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
        });
    }
    String::from_utf8(bytes).map_err(|_| ConfigError::PresetNotUtf8 {
        path: path.to_path_buf(),
    })
}

/// プリセット名を `[a-z0-9-]{1,64}` に制限する。
///
/// 区切り文字 (`/`・`.` 等) を排除し、親ディレクトリ参照を不可能にする。
fn validate_name(name: &str) -> Result<(), ConfigError> {
    let is_valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if is_valid {
        return Ok(());
    }
    Err(ConfigError::PresetNameInvalid {
        name: name.to_string(),
    })
}

/// 同梱プリセットを名前で引く。
fn bundled(name: &str) -> Option<&'static str> {
    // Legacy preset references keep user overrides; only the bundled fallback is renamed.
    let name = if name == "role-oracle" {
        "role-advisor"
    } else {
        name
    };
    BUNDLED
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, body)| *body)
        .or_else(|| {
            crate::agent_categories::CATEGORIES
                .iter()
                .find(|category| category.overlay_preset == name)
                .map(|category| category.overlay_body)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: 同梱 role / family / category プリセットの一覧 / When: ユーザー上書きなしで解決する
    // Then: すべて登録済みで、family の既定本文だけが空である
    #[test]
    fn bundled_store_contains_all_role_family_category_presets() {
        let bundled_names = [
            "role-orchestrator",
            "role-explorer",
            "role-worker",
            "role-worker-deepseek-v4p1-flash",
            "role-reviewer",
            "role-reviewer-gpt",
            "family-claude",
            "family-openai-reasoning",
            "family-gpt",
            "family-gemini",
            "family-kimi",
            "family-generic",
            "category-quick",
            "category-wide",
            "category-focused",
            "category-module-fix",
            "category-visual",
            "category-writing",
            "category-research",
            "category-plan-review",
            "category-requirements",
            "category-optimization",
            "category-tool-execution",
            "category-lesson",
            "category-lesson-review",
            "category-intake",
        ];

        for name in bundled_names {
            let body =
                PresetStore::resolve(name, None).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(PresetStore::origin(name, None), Some(PresetOrigin::Bundled));
            assert_eq!(body.is_empty(), name.starts_with("family-"), "{name}");
        }
    }

    // Given: the bundled Orchestrator preset, shared by conversation roots and lane roots
    // When: it is resolved
    // Then: it asks for decisions as one grouped `ask_user` with `refs`, names `plan_task_id`,
    // never offers `supersedes` without excluding lane roots, and asks for no leaf per delegate
    #[test]
    fn orchestrator_preset_registers_decisions_without_per_delegate_leaves() {
        let body = PresetStore::resolve("role-orchestrator", None).unwrap();
        for required in [
            "関連する判断は 1 回の `ask_user`",
            "`refs`",
            "`supersedes`",
            "`plan_task_id`",
        ] {
            assert!(body.contains(required), "{required}");
        }
        for line in body.lines().filter(|line| line.contains("`supersedes`")) {
            assert!(
                line.contains("lane root は `supersedes` を使えない"),
                "{line}"
            );
        }
        for removed in ["delegate を単位に", "葉を置く"] {
            assert!(!body.contains(removed), "{removed}");
        }
    }
}
