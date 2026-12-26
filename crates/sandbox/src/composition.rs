//! ツール実行のための本番用コンポジションルートを提供します。
//!
//! ADR 0021 の方針に基づき、このモジュールは fail-closed として振る舞います。
//! プラットフォームの backend（ADR 0052、[`crate::platform`]）の検出に失敗した場合はその場で
//! 呼び出し元へエラーを伝播し、サンドボックスなしでの実行へのフォールバックは一切行いません。
//! 通常の構築は常に platform の backend、明示的に審査された例外だけが非隔離です。

use std::{path::PathBuf, sync::Arc};

use crate::{
    config::SandboxConfig,
    error::SandboxError,
    exec::{CommandSpec, Sandbox, WrappedCommand},
};

/// ツール実行に用いる本番用サンドボックスを構築します。
///
/// 検出に失敗した場合はフォールバックせず、エラーをそのまま返します
/// (fail-closed)。
pub fn production_sandbox(config: SandboxConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    crate::platform::detect(config)
}

/// ADR 0021 の承認済みエスカレーション例外として非隔離経路を構築します。
///
/// 呼び出しごとの明示的な審査・承認を経た opt-out と、審査を省く yolo モードの shell
/// 専用です（ADR 0055）。
/// `production_sandbox` の検出失敗時のフォールバックには使いません。
/// evorch のプロセス環境（HOME、認証設定、agent socket 等）を継承し、
/// `CommandSpec::extra_env` を上書きとして適用します。シェル設定は読み込みません。
pub fn unsandboxed() -> Arc<dyn Sandbox> {
    Arc::new(ReviewedHostSandbox { tmpdir: None })
}

/// [`unsandboxed`] with `TMPDIR` set to the scratch directory the sandboxed shell uses.
pub fn unsandboxed_with_tmpdir(tmpdir: PathBuf) -> Arc<dyn Sandbox> {
    Arc::new(ReviewedHostSandbox {
        tmpdir: Some(tmpdir),
    })
}

/// Only the reviewed composition entry point can construct this host execution path.
struct ReviewedHostSandbox {
    tmpdir: Option<PathBuf>,
}

impl Sandbox for ReviewedHostSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        let mut env = spec.extra_env;
        if let Some(tmpdir) = &self.tmpdir {
            env.retain(|(key, _)| key != "TMPDIR");
            env.push(("TMPDIR".into(), tmpdir.to_string_lossy().into_owned()));
        }
        Ok(WrappedCommand {
            fds: Default::default(),
            program: spec.program,
            args: spec.args,
            cwd: spec.cwd,
            inherit_env: true,
            env,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::exec::CommandSpec;

    // Given: an explicit opt-out / When: wrapping / Then: command, cwd and extra env are preserved.
    #[test]
    fn command_is_passed_through_when_unsandboxed_is_requested() {
        let spec = CommandSpec {
            program: "sh".into(),
            args: vec!["-c".into(), "printf approved".into()],
            cwd: Some(PathBuf::from("/workspace")),
            extra_env: vec![("ESCALATION_TEST".into(), "yes".into())],
        };
        let wrapped = unsandboxed().wrap(spec.clone()).expect("wrap");
        assert!(wrapped.inherit_env);
        assert_eq!(wrapped.program, spec.program);
        assert_eq!(wrapped.args, spec.args);
        assert_eq!(wrapped.cwd, spec.cwd);
        assert!(wrapped.env.contains(&spec.extra_env[0]));
        assert!(!wrapped.env.iter().any(|(key, _)| key == "TMPDIR"));
    }

    // Given: an opt-out with a thread scratch / When: wrapping / Then: TMPDIR names that scratch
    #[test]
    fn unsandboxed_with_tmpdir_overrides_tmpdir_only() {
        let spec = CommandSpec {
            program: "sh".into(),
            args: vec!["-c".into(), "true".into()],
            cwd: None,
            extra_env: vec![
                ("TMPDIR".into(), "/tmp".into()),
                ("KEEP".into(), "yes".into()),
            ],
        };
        let wrapped = unsandboxed_with_tmpdir(PathBuf::from("/var/tmp/evo-1-x/t-a"))
            .wrap(spec)
            .expect("wrap");
        assert!(wrapped.inherit_env);
        assert_eq!(
            wrapped.env,
            vec![
                ("KEEP".to_owned(), "yes".to_owned()),
                ("TMPDIR".to_owned(), "/var/tmp/evo-1-x/t-a".to_owned()),
            ]
        );
    }
}
