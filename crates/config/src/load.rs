//! レイヤード構成の読み込みオプションと、各層のマージ処理。
//!
//! レイヤーの優先順位 (低い順):
//! 組み込み既定値 < ユーザ層 < プロジェクト層 < 環境変数層 < CLI 上書き。
//! プロジェクト層は `role_profile` と `sandbox.cpu_limit` を設定でき、
//! それ以外のキーは警告して無視する。`[cloud]` だけはマージせず、
//! [`project_cloud_config`] が個別に読んで判定する (ADR 0056)。

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use crate::env;
use crate::error::ConfigError;
use crate::include;
use crate::main_file_identity::MainFileIdentity;
use crate::merge::deep_merge;
use crate::migrate;
use crate::types::Config;

/// ユーザ層のメイン設定ファイル名。
pub(crate) const USER_MAIN_FILE: &str = "config.toml";

/// The `[sandbox]` key whose value only the main user file may set.
const AUTO_REVIEW_PROMPT_KEY: &str = "auto_review_prompt";

/// The `[sandbox]` key that only the defaults and the user layers set.
const REQUIRED_CHECKS_KEY: &str = "merge_required_checks";

/// プロジェクト層の設定ディレクトリ名。
pub const PROJECT_CONFIG_DIR: &str = ".agents/evorch";

/// File-local snapshots for executable/capability settings. Restore the trusted
/// subsections after merging project/env/CLI data (only restart within core).
const TRUSTED_SECTIONS: &[&str] = &[
    "comment_checker",
    "tools",
    "pull_requests",
    "core",
    "issue_submission",
    "discord",
    "federation",
    "cloud",
];

/// [`Config::load`] の読み込みオプション。
#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// プロジェクト層の基準ディレクトリ。
    ///
    /// `Some` の場合 `<dir>/.agents/evorch/config.toml` のみを読み込む。
    /// `None` の場合はプロジェクト層をスキップする。
    pub project_dir: Option<PathBuf>,

    /// ユーザ層の設定ディレクトリ (`<dir>/config.toml` と、そのルートの `include` が明示したファイル)。
    ///
    /// `None` の場合は実際のユーザ設定ディレクトリ
    /// (`$XDG_CONFIG_HOME/evorch` または `~/.config/evorch`) を遅延解決する。
    /// テストから実際のホームを isolation するための上書きポイント。
    pub user_config_dir: Option<PathBuf>,

    /// The directory that relative `include` paths, the legacy `config.d` check and the identity
    /// of the main file are taken from, instead of `user_config_dir`. A save that edits a scratch
    /// copy of the main file sets it to the real directory, so the copy resolves the same files.
    pub include_base_dir: Option<PathBuf>,

    /// CLI 上書きレイヤー (最も優先度が高い)。
    ///
    /// マージ済み設定値へ最後に深マージされる。
    pub cli_overrides: Option<toml::Value>,

    /// パスが完全一致する設定ファイルの内容を、ディスクの代わりに使用する。
    ///
    /// Current-format overrides for consumers that already own normalized values.
    /// For raw file replacement (including migration), use
    /// [`Config::load_unresolved_with_file_text`]. Values must be current format.
    /// 上書き値にはマイグレーションを適用しない。メインファイルは未作成でも使用できる。
    pub file_overrides: BTreeMap<PathBuf, toml::Value>,

    /// 環境変数レイヤーを有効にするか。
    pub read_env: bool,

    /// 注入可能な環境変数ソース。
    ///
    /// `read_env == true` かつ `Some` の場合は実際の環境変数の代わりにこのマップを
    /// 使う (テスト用)。`read_env == true` かつ `None` の場合は [`std::env::vars`]
    /// を使う。`read_env == false` の場合は参照されない。
    pub env: Option<BTreeMap<String, String>>,
}

impl Default for LoadOptions {
    /// 既定値: ディレクトリ・CLI 上書き・環境変数ソースなし、環境変数レイヤー有効。
    fn default() -> Self {
        Self {
            project_dir: None,
            user_config_dir: None,
            include_base_dir: None,
            cli_overrides: None,
            file_overrides: BTreeMap::new(),
            read_env: true,
            env: None,
        }
    }
}

impl Config {
    /// Re-read at each restart request. This snapshot is independent of general
    /// settings reload, projects, environment variables and CLI overrides.
    pub fn load_restart_settings(config_dir: &Path) -> Result<crate::RestartConfig, ConfigError> {
        Ok(Self::load_strict(&LoadOptions {
            user_config_dir: Some(config_dir.to_owned()),
            read_env: false,
            ..Default::default()
        })?
        .core
        .restart)
    }

    /// Re-read the user layer at the point of issue submission, without
    /// applying any project, environment, or CLI overrides.
    pub fn load_issue_submission_settings(config_dir: &Path) -> Result<Self, ConfigError> {
        Self::load_strict(&LoadOptions {
            user_config_dir: Some(config_dir.to_owned()),
            read_env: false,
            ..Default::default()
        })
    }

    /// [`Self::load_discord_settings`] and the bindings of the text that stay closed (the Phase 1
    /// form), which no host judgement may open.
    pub fn load_discord_state(
        config_dir: &Path,
    ) -> Result<(crate::DiscordConfig, Vec<crate::ClosedDiscordBinding>), ConfigError> {
        let config = Self::load_strict(&LoadOptions {
            user_config_dir: Some(config_dir.to_owned()),
            read_env: false,
            ..Default::default()
        })?;
        Ok((config.discord, config.discord_closed))
    }

    /// Re-read the user layer for the Discord bindings, without applying any project,
    /// environment, or CLI override. The host judges a binding from this, never from
    /// a configuration another layer could have shaped.
    pub fn load_discord_settings(config_dir: &Path) -> Result<crate::DiscordConfig, ConfigError> {
        Ok(Self::load_strict(&LoadOptions {
            user_config_dir: Some(config_dir.to_owned()),
            read_env: false,
            ..Default::default()
        })?
        .discord)
    }

    /// オプションに従って各レイヤーを読み込み、マージした設定を返す。
    ///
    /// レイヤーの優先順位 (低い順):
    ///
    /// 1. 組み込み既定値 ([`Config::default`] を TOML 経由で [`toml::Value`] にした
    ///    もの。マイグレーションは通さない — 既に現行バージョンのため)。
    /// 2. ユーザ層 (`config.toml` → そのルートの `include` 配列が明示したファイルを配列順、
    ///    glob 内はパス辞書順。`config.d` は自動では読まない。[`crate::IncludeReport`] 参照)。
    /// 3. プロジェクト層 (`.agents/evorch/config.toml` のみ)。
    ///    `version` と `role_profile` 以外は警告して無視する。ただし `sandbox.cpu_limit`
    ///    は共通設定に混ぜず、[`project_cpu_limit`] で独立して読み取る。
    /// 4. 環境変数層 (`EVORCH_` プレフィックス、[`Option::env`] が `Some` なら
    ///    注入ソースを優先)。
    /// 5. CLI 上書き。
    ///
    /// 最後に `role_profile` の選択を実効の `agents` / `routing` に反映する
    /// ([`Config::load_unresolved`] は反映しない)。
    ///
    /// ディスクから読む各ファイルは TOML パース後、マージ前に [`crate::migrate::run_layer`]
    /// をファイル単位で通す。新名 advisor route の暗黙 chain は全層マージ後に確定する。
    /// `file_overrides` の値は現行形式としてそのまま使用する。
    /// 上書きのない、存在しないファイル・ディレクトリは黙ってスキップする。
    ///
    /// # Errors
    ///
    /// - 組み込み既定値の直列化・再パースに失敗した場合
    ///   ([`ConfigError::Migration`]。型定義が TOML 往復可能である限り発生しない)。
    /// - ファイル読み取りに失敗した場合 (`NotFound` 以外の I/O エラー、
    ///   [`ConfigError::Io`])。
    /// - TOML パースに失敗した場合、またはドロップインのルートがテーブルでない
    ///   場合 ([`ConfigError::Parse`])。
    /// - ファイルの `version` が現行より大きい、または整数として読み取れない
    ///   場合 ([`ConfigError::UnsupportedVersion`] / [`ConfigError::Migration`])。
    /// - 環境変数のパスが衝突する場合 ([`ConfigError::InvalidEnvValue`])。
    /// - マージ済み設定に平文 credential フィールドがある場合
    ///   ([`ConfigError::InvalidField`])。未知フィールドは警告して無視する。
    /// - 自己改善ドラフト設定の値が許容範囲外の場合 ([`ConfigError::InvalidField`])。
    /// - 厳格な読み込みで、ロールのチェーンが存在しない route を参照する場合や、モデルの
    ///   種別がチェーン・route・`default_model` と合わない場合 ([`Config::chain_problems`]、
    ///   [`ConfigError::InvalidField`])。通常の読み込みでは警告にとどめる。
    /// - マージ済みの値を [`Config`] にデシリアライズできない場合 (該当する
    ///   エラーバリアントが存在しないため、経緯を文字列に載せた
    ///   [`ConfigError::Migration`] として報告する)。
    pub fn load(opts: &LoadOptions) -> Result<Config, ConfigError> {
        let (mut config, mixed) = Self::load_with_unknown_field_policy(opts, false)?;
        config.apply_role_profile(mixed);
        Ok(config)
    }

    /// 未知フィールドもエラーにする厳格な読み込み。設定の検証に使う。
    pub fn load_strict(opts: &LoadOptions) -> Result<Config, ConfigError> {
        let (mut config, mixed) = Self::load_with_unknown_field_policy(opts, true)?;
        config.apply_role_profile(mixed);
        Ok(config)
    }

    /// `role_profile` の選択を反映せずに読み込む。
    ///
    /// トップレベルの `agents` / `routing` は `default` プロファイルのまま残るため、
    /// 設定画面でプロファイルごとの値を編集する用途に使う。
    pub fn load_unresolved(opts: &LoadOptions) -> Result<Config, ConfigError> {
        Self::load_with_unknown_field_policy(opts, false).map(|(config, _)| config)
    }

    /// Compose the exact raw text at the file's normal layer position.
    ///
    /// Unlike `file_overrides`, this parses and migrates the text exactly like a
    /// disk file. Missing main files are supported; undiscovered paths (including
    /// new drop-ins) and conflicting current-format overrides are errors.
    /// The selected role profile is not applied.
    ///
    /// # Errors
    /// Returns normal loader errors, or an error if the replacement was not read.
    pub fn load_unresolved_with_file_text(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
    ) -> Result<Config, ConfigError> {
        Self::load_with_file_text(opts, path, text, false).map(|(config, _)| config)
    }

    /// [`Self::load_unresolved_with_file_text`] followed by the model kind check that every save
    /// makes. A problem is reported as the load reports a failure: if a file named by `include`
    /// contributed, from safe information only, so a provider or model name of that file is not
    /// returned.
    ///
    /// # Errors
    /// Returns the loader's errors, or the first model kind problem of the composed configuration.
    pub fn load_checked_with_file_text(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
    ) -> Result<Config, ConfigError> {
        let (config, included) = Self::load_with_file_text(opts, path, text, false)?;
        match config.model_kind_problems().into_iter().next() {
            Some(problem) => Err(crate::merged_diag::Diag::new(included).confine(problem)),
            None => Ok(config),
        }
    }

    /// [`Self::load_unresolved_with_file_text`] held to the strict load the core starts with:
    /// the candidate is checked in the real layers without any scratch copy of the files.
    ///
    /// # Errors
    /// Returns the strict loader's errors, or an error if the replacement was not read.
    pub fn load_strict_with_file_text(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
    ) -> Result<Config, ConfigError> {
        let (mut config, mixed) = Self::load_with_file_text(opts, path, text, true)?;
        config.apply_role_profile(mixed);
        Ok(config)
    }

    fn load_with_file_text(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
        strict: bool,
    ) -> Result<(Config, bool), ConfigError> {
        if opts.file_overrides.contains_key(path) {
            return Err(crate::save::invalid_field(
                &path.display().to_string(),
                "save target is masked by a current-format file override",
            ));
        }
        let mut source = FileSource {
            replacement: Some((path, text)),
            consumed: false,
            included_read: false,
        };
        let loaded = Self::load_with_hint(opts, strict, &mut source, false)?;
        if !source.consumed {
            return Err(crate::save::invalid_field(
                &path.display().to_string(),
                "save target was not loaded; files outside the main file and its include list are not supported",
            ));
        }
        Ok(loaded)
    }

    /// Whether the layers (the user file with its drop-ins, the environment and command-line
    /// overrides, with `text` read as the file at `path`) define the provider `name`.
    ///
    /// Only the merge is done: nothing is deserialized or checked, so a reference to a provider
    /// that `text` lacks (a tool description, a route) does not get in the way.
    ///
    /// # Errors
    /// Returns file, syntax or migration errors of a layer, or an error if `path` was not read.
    pub(crate) fn layers_define_provider(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
        name: &str,
    ) -> Result<bool, ConfigError> {
        Ok(Self::merged_provider(opts, path, text, name)?.is_some())
    }

    /// Whether the layers (as for [`Self::layers_define_provider`]) define `key` of the provider
    /// `name`.
    ///
    /// # Errors
    /// Returns file, syntax or migration errors of a layer, or an error if `path` was not read.
    pub(crate) fn layers_define_provider_key(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
        name: &str,
        key: &str,
    ) -> Result<bool, ConfigError> {
        Ok(Self::merged_provider(opts, path, text, name)?
            .is_some_and(|provider| provider.get(key).is_some()))
    }

    fn merged_provider(
        opts: &LoadOptions,
        path: &Path,
        text: &str,
        name: &str,
    ) -> Result<Option<toml::Value>, ConfigError> {
        let mut merged = migrate::Layer::current(builtin_layer()?);
        let mut source = FileSource {
            replacement: Some((path, text)),
            consumed: false,
            included_read: false,
        };
        if let Some(dir) = opts.user_config_dir.clone().or_else(user_config_dir) {
            merge_user_layer(
                &mut merged,
                &dir,
                opts,
                &mut source,
                &mut include::Unlisted::default(),
            )?;
        }
        if !source.consumed {
            return Err(crate::save::invalid_field(
                &path.display().to_string(),
                "save target was not loaded; files outside the main file and its include list are not supported",
            ));
        }
        if opts.read_env {
            let vars: BTreeMap<String, String> = match &opts.env {
                Some(vars) => vars.clone(),
                None => std::env::vars().collect(),
            };
            merged.merge(migrate::Layer::current(env::build_layer(&vars)?));
        }
        if let Some(overrides) = &opts.cli_overrides {
            merged.merge(migrate::Layer::current(overrides.clone()));
        }
        Ok(merged
            .finish()
            .get("providers")
            .and_then(toml::Value::as_table)
            .and_then(|providers| providers.get(name))
            .cloned())
    }

    /// Treat this text as the only user layer; never discover home or neighbors.
    ///
    /// # Errors
    /// The text is not a valid configuration on top of the built-in layer.
    pub fn load_standalone_text(text: &str) -> Result<Config, ConfigError> {
        let mut source = FileSource {
            replacement: Some((Path::new("config.toml"), text)),
            consumed: false,
            included_read: false,
        };
        Self::load_with_hint(&LoadOptions::default(), false, &mut source, true)
            .map(|(config, _)| config)
    }

    fn load_with_unknown_field_policy(
        opts: &LoadOptions,
        reject_unknown_fields: bool,
    ) -> Result<(Config, bool), ConfigError> {
        Self::load_with_hint(
            opts,
            reject_unknown_fields,
            &mut FileSource::default(),
            false,
        )
    }

    fn load_with_hint(
        opts: &LoadOptions,
        reject_unknown_fields: bool,
        source: &mut FileSource<'_>,
        standalone: bool,
    ) -> Result<(Config, bool), ConfigError> {
        let mut unlisted = include::Unlisted::default();
        let config = Self::load_from_source(
            opts,
            reject_unknown_fields,
            source,
            standalone,
            &mut unlisted,
        )
        .map_err(|error| include::with_legacy_hint(error, &unlisted))?;
        Ok((config, source.included_read))
    }

    fn load_from_source(
        opts: &LoadOptions,
        reject_unknown_fields: bool,
        source: &mut FileSource<'_>,
        standalone: bool,
        unlisted: &mut include::Unlisted,
    ) -> Result<Config, ConfigError> {
        let mut merged = migrate::Layer::current(builtin_layer()?);

        let mut main_prompt = MainPrompt::default();
        if standalone {
            // The text is the only file: an `include` list is checked for its shape and
            // nothing else, so no other file is ever opened.
            if let Some(mut layer) =
                read_file_migrated(Path::new("config.toml"), &BTreeMap::new(), source)?
            {
                include::take_directive(&mut layer.value)?;
                main_prompt.value = main_file_prompt(&layer.value);
                merged.merge(layer);
            }
        } else if let Some(dir) = opts.user_config_dir.clone().or_else(user_config_dir) {
            main_prompt = merge_user_layer(&mut merged, &dir, opts, source, unlisted)?;
        }
        // From here on a failure is reported from safe information if an included file was
        // merged (see `merged_diag`).
        let diag = crate::merged_diag::Diag::new(source.included_read);

        // Executable configuration is trusted only through defaults and user/global files.
        let mut trusted = toml::Value::Table(toml::map::Map::from_iter(
            TRUSTED_SECTIONS
                .iter()
                .map(|section| ((*section).to_owned(), merged.value[*section].clone())),
        ));
        // A binding of the Phase 1 text is closed before anything is judged: it is neither read nor
        // allowed to fail the load (ADR 0049 §1, DC-4(a)).
        let discord_closed =
            diag.check(crate::types::discord_file::take_phase_one(&mut trusted))?;
        if !reject_unknown_fields {
            for path in diag.check(crate::strict::remove_unknown_fields(&mut trusted))? {
                tracing::warn!(field = %diag.field(&path), "ignoring unknown config field");
            }
        }
        diag.check(crate::strict::validate_strict(&trusted))?;
        diag.shape::<crate::CoreConfig>(&trusted["core"], "core")?;
        diag.shape::<crate::CommentCheckerConfig>(&trusted["comment_checker"], "comment_checker")?;
        diag.shape::<crate::ToolsConfig>(&trusted["tools"], "tools")?;
        diag.shape::<crate::PullRequestsConfig>(&trusted["pull_requests"], "pull_requests")?;
        diag.shape::<crate::FederationConfig>(&trusted["federation"], "federation")?;
        let cloud = diag.check(normalize_cloud(&trusted["cloud"]))?;
        let trusted_core: crate::CoreConfig = trusted["core"]
            .clone()
            .try_into()
            .map_err(|e| ConfigError::Migration(format!("invalid trusted core config: {e}")))?;
        diag.check(trusted_core.restart.validate())?;
        let checker: crate::CommentCheckerConfig = trusted["comment_checker"]
            .clone()
            .try_into()
            .map_err(|err| {
                ConfigError::Migration(format!("invalid trusted comment checker config: {err}"))
            })?;
        let tools: crate::ToolsConfig = trusted["tools"].clone().try_into().map_err(|err| {
            ConfigError::Migration(format!("invalid trusted tools config: {err}"))
        })?;

        let pull_requests: crate::PullRequestsConfig =
            trusted["pull_requests"].clone().try_into().map_err(|err| {
                ConfigError::Migration(format!("invalid trusted pull requests config: {err}"))
            })?;

        let issue_submission =
            diag.check(normalize_issue_submission(&trusted["issue_submission"]))?;
        let discord = diag.check(normalize_discord(&trusted["discord"]))?;

        let trusted_cpu_limit = sandbox_table(&mut merged.value)?.get("cpu_limit").cloned();
        if let Some(value) = &trusted_cpu_limit
            && parse_cpu_limit(value).is_none()
        {
            return Err(crate::save::invalid_field(
                "sandbox.cpu_limit",
                "must be a positive integer no greater than 4294967295",
            ));
        }

        // Like the CPU limit, the required-check list is taken after the defaults and the user
        // layers only, and put back after the project, environment and command line merged.
        let trusted_required_checks = sandbox_table(&mut merged.value)?
            .get(REQUIRED_CHECKS_KEY)
            .cloned();

        if !standalone && let Some(dir) = &opts.project_dir {
            merge_project_layer(&mut merged.value, dir, &opts.file_overrides, source)?;
        }

        if !standalone && opts.read_env {
            let vars: BTreeMap<String, String> = match &opts.env {
                Some(vars) => vars.clone(),
                None => std::env::vars().collect(),
            };
            merged.merge(migrate::Layer::current(env::build_layer(&vars)?));
        }

        if !standalone && let Some(overrides) = &opts.cli_overrides {
            merged.merge(migrate::Layer::current(overrides.clone()));
        }

        let mut merged = merged.finish();
        let sandbox = sandbox_table(&mut merged)?;
        if let Some(limit) = trusted_cpu_limit {
            sandbox.insert("cpu_limit".to_owned(), limit);
        } else {
            sandbox.remove("cpu_limit");
        }
        if let Some(checks) = trusted_required_checks {
            sandbox.insert(REQUIRED_CHECKS_KEY.to_owned(), checks);
        } else {
            sandbox.remove(REQUIRED_CHECKS_KEY);
        }
        // The review guidance comes from the main user file only, never from an included file, the
        // project, the environment or the command line.
        if let Some(prompt) = main_prompt.value {
            sandbox.insert(AUTO_REVIEW_PROMPT_KEY.to_owned(), prompt);
        } else {
            sandbox.remove(AUTO_REVIEW_PROMPT_KEY);
        }
        let core = merged
            .get_mut("core")
            .and_then(toml::Value::as_table_mut)
            .ok_or_else(|| crate::save::invalid_field("core", "must be a table"))?;
        core.insert(
            "restart".into(),
            toml::Value::try_from(trusted_core.restart)
                .map_err(|e| ConfigError::Migration(e.to_string()))?,
        );

        if !reject_unknown_fields {
            for path in diag.check(crate::strict::remove_unknown_fields(&mut merged))? {
                tracing::warn!(field = %diag.field(&path), "ignoring unknown config field");
            }
        }
        // Do not accept modes or destinations from untrusted layers.
        merged["issue_submission"] = issue_submission;
        merged["discord"] = discord;
        merged["federation"] = trusted["federation"].clone();
        merged["cloud"] = cloud;
        diag.check(crate::strict::validate_strict(&merged))?;
        merged["comment_checker"] = toml::Value::try_from(checker)
            .map_err(|err| ConfigError::Migration(err.to_string()))?;
        merged["tools"] =
            toml::Value::try_from(tools).map_err(|err| ConfigError::Migration(err.to_string()))?;
        merged["pull_requests"] = toml::Value::try_from(pull_requests)
            .map_err(|err| ConfigError::Migration(err.to_string()))?;
        diag.shape::<Config>(&merged, "")?;
        let mut config: Config = merged.try_into().map_err(|err| {
            ConfigError::Migration(format!("failed to deserialize merged config: {err}"))
        })?;
        config.discord_closed = discord_closed;
        if config.sandbox.auto_review_prompt.is_some() {
            config.auto_review_prompt_source = main_prompt.source;
        }
        diag.check(config.core.restart.validate())?;
        diag.check(config.self_improvement.validate())?;
        diag.check(config.storage.validate())?;
        diag.check(config.pull_requests.validate())?;
        diag.check(config.sandbox.validate())?;
        diag.check(config.federation.validate())?;
        diag.check(config.cloud.validate())?;
        diag.check(config.compaction.idle.validate())?;
        diag.check(config.validate_model_tool_descriptions())?;
        diag.check(config.validate_sdk_fallback())?;
        diag.check(config.resident_session_limit().map(drop))?;

        // 未定義 route の参照とモデルの種別の不一致 (ADR 0038) は、厳格な読み込みではエラー、
        // 通常の読み込みではそのチェーンを使う時点のエラーに委ねて警告だけにする
        // (他のロールは動かせる)。
        let mut problems = config.chain_problems().into_iter();
        if reject_unknown_fields && let Some(error) = problems.next() {
            return Err(diag.confine(error));
        }
        for error in problems {
            tracing::warn!(error = %diag.confine(error), "role chain is misconfigured; it fails when used");
        }
        // A review route shared with the Worker chain is allowed: the chain is used as
        // written, it just may not give an independent review.
        for (prefix, overlap) in config.review_route_overlap_warnings() {
            tracing::warn!(
                path = %diag.field(&overlap.path(&prefix)),
                category = diag.name(overlap.category.as_deref().unwrap_or("base")),
                route = %diag.name(&overlap.route),
                "final-review route is also in the effective Worker chain; \
                 this configuration is accepted but the review may not be independent"
            );
        }
        Ok(config)
    }
}

/// Only the user layers reach here (`trusted` is taken before the project, environment and
/// CLI layers merge), so a binding can be neither enabled nor changed from them.
fn normalize_discord(section: &toml::Value) -> Result<toml::Value, ConfigError> {
    // The parser echoes the offending value, which may be a pasted secret; say only that
    // the shape is wrong.
    let file: crate::DiscordFile = section.clone().try_into().map_err(|_: toml::de::Error| {
        crate::save::invalid_field(
            "discord",
            "settings have the wrong shape; check the types of the Discord keys",
        )
    })?;
    let settings = crate::DiscordConfig::try_from(file)?;
    toml::Value::try_from(settings)
        .map_err(|_| crate::save::invalid_field("discord", "cannot normalize settings"))
}

fn normalize_issue_submission(section: &toml::Value) -> Result<toml::Value, ConfigError> {
    let settings: crate::IssueSubmissionConfig = section.clone().try_into().map_err(|_| {
        crate::save::invalid_field("issue_submission", "invalid mode or GitHub.com owner/repo")
    })?;
    toml::Value::try_from(settings)
        .map_err(|_| crate::save::invalid_field("issue_submission", "cannot normalize settings"))
}

/// The parser echoes the offending value, which may be a pasted token; say only that the
/// shape is wrong.
fn normalize_cloud(section: &toml::Value) -> Result<toml::Value, ConfigError> {
    let wrong_shape = || {
        crate::save::invalid_field(
            "cloud",
            "settings have the wrong shape; check the types of the cloud keys",
        )
    };
    // Serde would also read the struct positionally from an array.
    if !section.is_table() {
        return Err(wrong_shape());
    }
    let settings: crate::CloudConfig = section.clone().try_into().map_err(|_| wrong_shape())?;
    toml::Value::try_from(settings).map_err(|_| wrong_shape())
}

/// 組み込み既定値レイヤー (最も優先度が低い) を構築する。
///
/// [`Config::default`] を TOML 文字列へ直列化してから [`toml::Value`] に戻すことで、
/// ファイル読み込みと同じ表現に揃える。マイグレーションは通さない (既に現行
/// バージョンのため)。
fn builtin_layer() -> Result<toml::Value, ConfigError> {
    let serialized = toml::to_string(&Config::default()).map_err(|err| {
        ConfigError::Migration(format!("failed to serialize builtin config: {err}"))
    })?;
    toml::from_str(serialized.as_str())
        .map_err(|err| ConfigError::Migration(format!("failed to parse builtin config: {err}")))
}

/// 環境変数から既定のユーザ設定ディレクトリを解決する。
///
/// `$XDG_CONFIG_HOME` (空でない) があれば `<それ>/evorch`、なければ
/// `$HOME/.config/evorch`。どちらも解決できない場合は `None`。
/// ユーザ層の読み込みや既定保存先の問い合わせ時に遅延解決する。
pub fn user_config_dir() -> Option<PathBuf> {
    user_config_dir_from(
        std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// ユーザ層メイン設定の既定保存先を返す。
///
/// [`user_config_dir`] に `config.toml` を連結する。ユーザ設定ディレクトリを
/// 解決できない場合は `None`。ディレクトリやファイルの存在は問わず、作成もしない。
pub fn user_main_config_path() -> Option<PathBuf> {
    user_config_dir().map(|dir| dir.join(USER_MAIN_FILE))
}

/// プロジェクト層メイン設定の既定保存先 (`<project_dir>/.agents/evorch/config.toml`) を返す。
///
/// ディレクトリやファイルの存在は問わず、作成もしない。
pub fn project_main_config_path(project_dir: &Path) -> PathBuf {
    project_dir.join(PROJECT_CONFIG_DIR).join(USER_MAIN_FILE)
}

pub(crate) fn user_config_dir_from(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let xdg = xdg.filter(|dir| !dir.is_empty());
    if let Some(xdg) = xdg {
        return Some(PathBuf::from(xdg).join("evorch"));
    }
    let home = home.filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("evorch"))
}

/// プロジェクト層が設定できるキー。それ以外はユーザ設定だけが決める。
const PROJECT_KEYS: &[&str] = &["version", "role_profile"];

/// The user layer: the main file, then the files its root `include` list names, in list order.
///
/// A file the list does not name is not read, whichever directory it is in. `unlisted` gets the
/// legacy `config.d` files left out, so a failure later in the load can tell the user why.
fn merge_user_layer(
    merged: &mut migrate::Layer,
    dir: &Path,
    opts: &LoadOptions,
    source: &mut FileSource<'_>,
    unlisted: &mut include::Unlisted,
) -> Result<MainPrompt, ConfigError> {
    let main = dir.join(USER_MAIN_FILE);
    let mut directive = None;
    let mut prompt = MainPrompt::default();
    let mut read_id = None;
    if let Some(mut layer) = read_layer_with_id(
        &main,
        &opts.file_overrides,
        source,
        false,
        Some(&mut read_id),
    )? {
        directive = include::take_directive(&mut layer.value)?;
        prompt.value = main_file_prompt(&layer.value);
        if prompt.value.is_some()
            && let Some(id) = read_id
        {
            prompt.source = MainFileIdentity::bind(&main, id);
        }
        merged.merge(layer);
    }
    let (resolution, legacy) = resolve_user_includes(dir, opts, directive.as_deref())?;
    *unlisted = legacy;
    for file in &resolution.files {
        let Some(layer) = read_included_migrated(file, &opts.file_overrides, source)? else {
            continue;
        };
        include::reject_nested(&layer.value, file)?;
        source.included_read = true;
        merged.merge(layer);
    }
    Ok(prompt)
}

/// What the main user file says about `sandbox.auto_review_prompt`, and the file it was read from.
#[derive(Default)]
struct MainPrompt {
    value: Option<toml::Value>,
    source: Option<MainFileIdentity>,
}

/// The raw value of the key; a missing section or key is simply no value.
fn main_file_prompt(layer: &toml::Value) -> Option<toml::Value> {
    layer.get("sandbox")?.get(AUTO_REVIEW_PROMPT_KEY).cloned()
}

/// Expands the `include` list of the main file in `dir` (names and metadata only) and logs
/// what is missing or left out.
fn resolve_user_includes(
    dir: &Path,
    opts: &LoadOptions,
    directive: Option<&[String]>,
) -> Result<(include::Resolution, include::Unlisted), ConfigError> {
    let base = opts.include_base_dir.as_deref().unwrap_or(dir);
    let main = base.join(USER_MAIN_FILE);
    let resolution = include::resolve(
        directive.unwrap_or_default(),
        &include::Context {
            base,
            main: &main,
            home: include::home_dir(),
            overridden: &opts.file_overrides,
        },
    )?;
    let unlisted = include::Unlisted {
        files: include::legacy_unlisted(base, &main, &resolution.files),
        list_defined: directive.is_some(),
    };
    for path in &resolution.missing {
        tracing::warn!(path = %path.display(), "included config file does not exist; skipping it");
    }
    if !unlisted.files.is_empty() {
        tracing::warn!(
            count = unlisted.files.len(),
            dir = %base.join("config.d").display(),
            "{}",
            include::legacy_hint(&unlisted)
        );
    }
    Ok((resolution, unlisted))
}

/// What the user layer's `include` list resolves to now, reading no file but the main one.
///
/// `main_text` is the text of the main file to judge (a candidate not yet written); `None`
/// reads the file on disk (no file: no list). The rules are those of the load. This is a
/// diagnosis for a settings screen: a file that is missing is reported, not an error.
///
/// # Errors
/// The text is not TOML, or the list is malformed or names something that is not a regular file.
pub fn inspect_includes(
    opts: &LoadOptions,
    main_text: Option<&str>,
) -> Result<crate::IncludeReport, ConfigError> {
    let Some(dir) = opts.user_config_dir.clone().or_else(user_config_dir) else {
        return Ok(crate::IncludeReport::default());
    };
    let main = dir.join(USER_MAIN_FILE);
    let text = match main_text {
        Some(text) => Some(text.to_owned()),
        None => match std::fs::read_to_string(&main) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        },
    };
    let mut directive = None;
    if let Some(text) = text {
        let table = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: main.clone(),
            source,
        })?;
        directive = include::take_directive(&mut toml::Value::Table(table))?;
    }
    let (resolution, legacy_unlisted) = resolve_user_includes(&dir, opts, directive.as_deref())?;
    Ok(crate::IncludeReport {
        files: resolution.files,
        missing: resolution.missing,
        legacy_unlisted: legacy_unlisted.files,
        list_defined: legacy_unlisted.list_defined,
    })
}

/// The included files (not the main file) that define the named role profile.
///
/// A profile an included file defines is owned by that file: the settings screen does not
/// create, change or delete it in the main file. Reads the included files only.
///
/// # Errors
/// The list or one of its files cannot be resolved or read.
pub fn role_profile_defining_files(
    opts: &LoadOptions,
    main_text: &str,
    name: &str,
) -> Result<Vec<PathBuf>, ConfigError> {
    let report = inspect_includes(opts, Some(main_text))?;
    let mut defining = Vec::new();
    for file in report.files {
        let Some(layer) =
            read_included_migrated(&file, &opts.file_overrides, &mut FileSource::default())?
        else {
            continue;
        };
        if layer
            .value
            .get("role_profiles")
            .and_then(|profiles| profiles.get(name))
            .is_some()
        {
            defining.push(file);
        }
    }
    Ok(defining)
}

/// The first included file (not the main file) that owns each of `routes`, named as (role
/// profile, route): for `default` (the top-level `[routing]`) a file that defines the route,
/// for a named profile a file that defines any part of the profile. A route no included file
/// owns has no entry. Reads the included files once.
///
/// What an included file owns is not extended in the main file by the automatic grouping
/// (#1989), as the settings screens do not edit such a role profile there.
///
/// # Errors
/// The list or one of its files cannot be resolved or read.
pub fn routes_defining_files(
    opts: &LoadOptions,
    main_text: &str,
    routes: &[(String, String)],
) -> Result<BTreeMap<(String, String), PathBuf>, ConfigError> {
    let report = inspect_includes(opts, Some(main_text))?;
    let mut defining = BTreeMap::new();
    for file in report.files {
        let Some(layer) =
            read_included_migrated(&file, &opts.file_overrides, &mut FileSource::default())?
        else {
            continue;
        };
        for (scope, route) in routes {
            let owns = if scope == crate::DEFAULT_ROLE_PROFILE {
                layer
                    .value
                    .get("routing")
                    .and_then(|routing| routing.get("routes"))
                    .and_then(|routes| routes.get(route))
                    .is_some()
            } else {
                layer
                    .value
                    .get("role_profiles")
                    .and_then(|profiles| profiles.get(scope))
                    .is_some()
            };
            if owns {
                defining
                    .entry((scope.clone(), route.clone()))
                    .or_insert_with(|| file.clone());
            }
        }
    }
    Ok(defining)
}

/// The included files (not the main file) that define the Discord binding `name`, in whole or in
/// part.
///
/// A binding an included file defines is owned by that file: Project settings does not edit it in
/// the main file, whose copy the included file would override or extend. Reads the included files
/// only.
///
/// # Errors
/// The list or one of its files cannot be resolved or read.
pub fn discord_binding_defining_files(
    opts: &LoadOptions,
    main_text: &str,
    name: &str,
) -> Result<Vec<PathBuf>, ConfigError> {
    let report = inspect_includes(opts, Some(main_text))?;
    let mut defining = Vec::new();
    for file in report.files {
        let Some(layer) =
            read_included_migrated(&file, &opts.file_overrides, &mut FileSource::default())?
        else {
            continue;
        };
        if layer
            .value
            .get("discord")
            .and_then(|discord| discord.get("bindings"))
            .and_then(|bindings| bindings.get(name))
            .is_some()
        {
            defining.push(file);
        }
    }
    Ok(defining)
}

fn sandbox_table(config: &mut toml::Value) -> Result<&mut toml::Table, ConfigError> {
    config
        .get_mut("sandbox")
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| crate::save::invalid_field("sandbox", "must be a table"))
}

fn parse_cpu_limit(value: &toml::Value) -> Option<NonZeroU32> {
    NonZeroU32::new(value.as_integer()?.try_into().ok()?)
}

/// Projects select a profile and may tighten CPU policy. The latter is returned
/// separately so it never affects the common CPU budget in `Config`.
fn merge_project_layer(
    merged: &mut toml::Value,
    project_dir: &Path,
    file_overrides: &BTreeMap<PathBuf, toml::Value>,
    source: &mut FileSource<'_>,
) -> Result<Option<NonZeroU32>, ConfigError> {
    let mut final_cpu_limit = None;
    let project_config_dir = project_dir.join(PROJECT_CONFIG_DIR);
    let legacy = include::project_legacy_files(&project_config_dir);
    if !legacy.is_empty() {
        tracing::warn!(
            dir = %project_config_dir.join("config.d").display(),
            count = legacy.len(),
            "a project's config.d is no longer read; move role_profile and sandbox.cpu_limit \
             into the project's config.toml"
        );
    }
    let path = project_config_dir.join(USER_MAIN_FILE);
    if let Some(layer) = read_file_migrated(&path, file_overrides, source)? {
        // The project's migration side table is not part of the global config.
        let mut value = layer.value;
        if let Some(table) = value.as_table_mut() {
            // `[cloud]` is never merged: it is read and judged on its own, so that a mistake in
            // it disables cloud lanes for this project only (see `project_cloud_config`).
            table.remove("cloud");
            match table.remove("sandbox") {
                Some(toml::Value::Table(mut sandbox)) => {
                    if let Some(value) = sandbox.remove("cpu_limit") {
                        final_cpu_limit = Some((path.clone(), value));
                    }
                    for field in sandbox.keys() {
                        tracing::warn!(path = %path.display(), field = %format_args!("sandbox.{field}"),
                            "ignoring project config field");
                    }
                }
                Some(_) => {
                    tracing::warn!(path = %path.display(), field = "sandbox",
                        "ignoring project sandbox settings: expected a table");
                }
                None => {}
            }
            table.retain(|key, _| {
                let allowed = PROJECT_KEYS.contains(&key);
                if !allowed {
                    tracing::warn!(
                        path = %path.display(),
                        field = %key,
                        "ignoring project config field"
                    );
                }
                allowed
            });
        }
        *merged = deep_merge(merged.clone(), value);
    }
    Ok(final_cpu_limit.and_then(|(path, value)| {
        let limit = parse_cpu_limit(&value);
        if limit.is_none() {
            tracing::warn!(target: "sandbox::cpu_budget::config",
                path = %path.display(), field = "sandbox.cpu_limit",
                "ignoring invalid project CPU limit: expected a positive u32; using the global limit");
        }
        limit
    }))
}

/// Reads only the project's explicit CPU limit. Absence or an invalid final
/// value inherits the global limit; a valid value is capped by the caller.
///
/// # Errors
/// Returns project file I/O, syntax and migration errors.
pub fn project_cpu_limit(project_dir: &Path) -> Result<Option<NonZeroU32>, ConfigError> {
    merge_project_layer(
        &mut toml::Value::Table(toml::Table::new()),
        project_dir,
        &BTreeMap::new(),
        &mut FileSource::default(),
    )
}

/// Reads only the project's `[cloud]` section. A project without one has not opted in.
///
/// # Errors
/// Returns project file I/O, syntax and migration errors, and a `[cloud]` section with an
/// unknown or credential-like key or a value of the wrong type.
pub fn project_cloud_config(project_dir: &Path) -> Result<crate::ProjectCloudConfig, ConfigError> {
    let path = project_main_config_path(project_dir);
    let Some(mut layer) = read_file_migrated(&path, &BTreeMap::new(), &mut FileSource::default())?
    else {
        return Ok(crate::ProjectCloudConfig::default());
    };
    let Some(section) = layer
        .value
        .as_table_mut()
        .and_then(|table| table.remove("cloud"))
    else {
        return Ok(crate::ProjectCloudConfig::default());
    };
    let wrong_shape = || {
        crate::save::invalid_field(
            "cloud",
            "settings have the wrong shape; check the types of the cloud keys",
        )
    };
    // Serde would also read the struct positionally from an array, opting in without
    // `enabled`.
    let table = section.as_table().ok_or_else(wrong_shape)?;
    crate::strict::validate_cloud_keys(table, crate::strict::PROJECT_CLOUD_KEYS)?;
    section
        .try_into()
        .map_err(|_: toml::de::Error| wrong_shape())
}

/// プロジェクト層が選択しているロール構成プロファイル名を返す。
///
/// ユーザ層や環境変数は参照しない。未設定なら `None`。
///
/// # Errors
/// プロジェクト設定ファイルの読み取り・パース・マイグレーションに失敗した場合。
pub fn project_role_profile(project_dir: &Path) -> Result<Option<String>, ConfigError> {
    let mut merged = toml::Value::Table(toml::map::Map::new());
    merge_project_layer(
        &mut merged,
        project_dir,
        &BTreeMap::new(),
        &mut FileSource::default(),
    )?;
    Ok(merged
        .get("role_profile")
        .and_then(toml::Value::as_str)
        .map(str::to_owned))
}

/// Only the source of raw bytes changes; parse, migration and merge stay shared.
#[derive(Default)]
struct FileSource<'a> {
    replacement: Option<(&'a Path, &'a str)>,
    consumed: bool,
    /// A file named by `include` was merged: a failure of the merged configuration may then
    /// quote it, so it is reported from safe information only (see `merged_diag`).
    included_read: bool,
}

/// Reads a file, recording its identity from the descriptor the text comes from (fstat on the
/// same open file) when the caller asks for it.
fn read_disk_text(
    path: &Path,
    read_id: Option<&mut Option<(u64, u64)>>,
) -> std::io::Result<String> {
    use std::io::Read;
    let Some(read_id) = read_id else {
        return std::fs::read_to_string(path);
    };
    let mut file = std::fs::File::open(path)?;
    *read_id = crate::main_file_identity::file_id(&file.metadata()?);
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Read a layer, preserving the migration-free contract of `file_overrides`.
fn read_file_migrated(
    path: &Path,
    file_overrides: &BTreeMap<PathBuf, toml::Value>,
    source: &mut FileSource<'_>,
) -> Result<Option<migrate::Layer>, ConfigError> {
    read_layer(path, file_overrides, source, false)
}

/// Read a file the main file includes. A failure names the file and where it fails, never the
/// text of the file (see [`ConfigError::IncludedParse`]).
fn read_included_migrated(
    path: &Path,
    file_overrides: &BTreeMap<PathBuf, toml::Value>,
    source: &mut FileSource<'_>,
) -> Result<Option<migrate::Layer>, ConfigError> {
    read_layer(path, file_overrides, source, true)
}

fn read_layer(
    path: &Path,
    file_overrides: &BTreeMap<PathBuf, toml::Value>,
    source: &mut FileSource<'_>,
    included: bool,
) -> Result<Option<migrate::Layer>, ConfigError> {
    read_layer_with_id(path, file_overrides, source, included, None)
}

/// [`read_layer`] that also reports the `(device, inode)` of the file it read from disk, taken
/// from the same descriptor the text was read through. An override or replacement reports none.
fn read_layer_with_id(
    path: &Path,
    file_overrides: &BTreeMap<PathBuf, toml::Value>,
    source: &mut FileSource<'_>,
    included: bool,
    read_id: Option<&mut Option<(u64, u64)>>,
) -> Result<Option<migrate::Layer>, ConfigError> {
    if let Some(value) = file_overrides.get(path) {
        let mut value = value.clone();
        drop_github(&mut value, path, included);
        return Ok(Some(migrate::Layer::current(value)));
    }
    let content = if let Some((_, text)) = source.replacement.filter(|(target, _)| *target == path)
    {
        source.consumed = true;
        text.to_owned()
    } else {
        match read_disk_text(path, read_id) {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        }
    };

    let table: toml::value::Table = match toml::from_str(content.as_str()) {
        Ok(table) => table,
        Err(failure) if included => {
            let (line, column) = failure
                .span()
                .map_or((1, 1), |span| line_and_column(&content, span.start));
            return Err(ConfigError::IncludedParse {
                path: path.to_path_buf(),
                line,
                column,
            });
        }
        Err(failure) => {
            return Err(ConfigError::Parse {
                path: path.to_path_buf(),
                source: failure,
            });
        }
    };
    let mut table = toml::Value::Table(table);
    drop_github(&mut table, path, included);
    let migrated = if included {
        migrate::run_included_layer(table)
    } else {
        migrate::run_layer(table)
    };
    migrated.map(Some).map_err(|error| match error {
        ConfigError::Migration(message) if included => {
            ConfigError::Migration(format!("included file {}: {message}", path.display()))
        }
        other => other,
    })
}

/// `[github]` is no part of the configuration: [`crate::read_github`] alone reads it, from the
/// main file's text.
fn drop_github(layer: &mut toml::Value, path: &Path, included: bool) {
    if crate::types::github::take_key(layer) && included {
        tracing::warn!(path = %path.display(), "ignoring [github] outside the main config.toml");
    }
}

/// The 1-based line and column of byte offset `offset` of `text`.
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let mut end = offset.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |row| row.chars().count())
        + 1;
    (line, column)
}

#[cfg(test)]
mod tests {
    use super::{read_file_migrated, user_config_dir_from};

    #[test]
    fn user_main_config_path_resolves_environment() {
        // Test the public helper in child processes: never mutate this parallel test process's env.
        const EXPECTED: &str = "EVORCH_CONFIG_TEST_EXPECTED_USER_MAIN_PATH";
        if let Ok(expected) = std::env::var(EXPECTED) {
            let expected = (!expected.is_empty()).then(|| std::path::PathBuf::from(expected));
            assert_eq!(crate::user_main_config_path(), expected);
            return;
        }

        for (xdg, home, expected) in [
            (Some("/x"), Some("/h"), "/x/evorch/config.toml"),
            (Some("/x"), None, "/x/evorch/config.toml"),
            (Some(""), Some("/h"), "/h/.config/evorch/config.toml"),
            (None, Some("/h"), "/h/.config/evorch/config.toml"),
            (None, None, ""),
            (Some(""), None, ""),
            (None, Some(""), ""),
            (Some(""), Some(""), ""),
        ] {
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test binary"));
            child.args([
                "--exact",
                "load::tests::user_main_config_path_resolves_environment",
                "--nocapture",
            ]);
            child.env(EXPECTED, expected);
            for (key, value) in [("XDG_CONFIG_HOME", xdg), ("HOME", home)] {
                if let Some(value) = value {
                    child.env(key, value);
                } else {
                    child.env_remove(key);
                }
            }
            let output = child.output().expect("run isolated helper test");
            assert!(
                output.status.success(),
                "XDG_CONFIG_HOME={xdg:?}, HOME={home:?}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn file_override_skips_migration_even_for_missing_file() {
        // Given: a current-format override omits the optional version field.
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join(".agents/evorch/config.toml");
        let candidate: toml::Value =
            toml::from_str("[metrics]\nenabled = false\n").expect("current-format candidate");
        let overrides = [(path.clone(), candidate.clone())].into();
        // When: resolving that exact path.
        let loaded = read_file_migrated(&path, &overrides, &mut super::FileSource::default())
            .expect("override");
        // Then: unlike migration, the override path does not insert a version field.
        assert_eq!(loaded.map(|layer| layer.value), Some(candidate));
        assert!(!path.exists());
    }

    #[test]
    fn file_override_requires_matching_path() {
        // Given: an override targets a different directory's identically named file.
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join(".agents/evorch/config.toml");
        let other = temp.path().join("other/.agents/evorch/config.toml");
        let candidate = toml::from_str("[metrics]\nenabled = false\n").expect("candidate");
        let overrides = [(other, candidate)].into();
        // When: resolving a missing file not in the map.
        let loaded = read_file_migrated(&path, &overrides, &mut super::FileSource::default())
            .expect("missing file");
        // Then: a matching filename alone cannot replace a different path.
        assert!(loaded.is_none());
    }

    #[test]
    fn user_config_dir_from_prefers_non_empty_xdg_config_home() {
        // Given: XDG_CONFIG_HOME is set to a non-empty path
        // When: the user config directory is resolved
        let result = user_config_dir_from(Some("/x"), Some("/h"));

        // Then: the XDG path is used as the base directory
        assert_eq!(result, Some(std::path::PathBuf::from("/x/evorch")));
    }

    #[test]
    fn user_config_dir_from_falls_back_for_empty_xdg_config_home() {
        // Given: XDG_CONFIG_HOME is empty and HOME is set
        // When: the user config directory is resolved
        let result = user_config_dir_from(Some(""), Some("/h"));

        // Then: the HOME path is used as the base directory
        assert_eq!(result, Some(std::path::PathBuf::from("/h/.config/evorch")));
    }

    #[test]
    fn user_config_dir_from_uses_home_when_xdg_config_home_is_unset() {
        // Given: XDG_CONFIG_HOME is unset and HOME is set
        // When: the user config directory is resolved
        let result = user_config_dir_from(None, Some("/h"));

        // Then: the HOME path is used as the base directory
        assert_eq!(result, Some(std::path::PathBuf::from("/h/.config/evorch")));
    }

    #[test]
    fn user_config_dir_from_returns_none_without_config_base_directories() {
        // Given: both XDG_CONFIG_HOME and HOME are unset or empty
        // When: the user config directory is resolved
        let result = user_config_dir_from(Some(""), None);

        // Then: no user config directory can be resolved
        assert_eq!(result, None);
    }
}
