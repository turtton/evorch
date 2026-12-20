//! ツール実行のための本番用コンポジションルートを提供します。
//!
//! ADR 0021 の方針に基づき、このモジュールは fail-closed として振る舞います。
//! bwrap の検出に失敗した場合はその場で呼び出し元へエラーを伝播し、
//! サンドボックスなしでの実行へのフォールバックは一切行いません。
//! Unix uses bubblewrap. Windows currently refuses every sandboxed command at wrap time.

use std::{path::PathBuf, sync::Arc};

#[cfg(unix)]
use crate::BwrapSandbox;
use crate::{
    bwrap::BwrapConfig,
    error::SandboxError,
    exec::{CommandSpec, Sandbox, WrappedCommand},
};

/// ツール実行に用いる本番用サンドボックスを構築します。
///
/// 検出に失敗した場合はフォールバックせず、エラーをそのまま返します
/// (fail-closed)。
pub fn production_sandbox(config: BwrapConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    platform(config, None)
}

/// Shared production entry point when the Core owns a spawn ledger.
pub fn platform_owned(
    config: BwrapConfig,
    ledger: &crate::SpawnLedger,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    platform(config, Some(ledger))
}

#[cfg(unix)]
fn platform(
    config: BwrapConfig,
    ledger: Option<&crate::SpawnLedger>,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    compose_with(|| match ledger {
        Some(ledger) => BwrapSandbox::detect_owned(config, ledger),
        None => BwrapSandbox::detect(config),
    })
}

#[cfg(windows)]
fn platform(
    _: BwrapConfig,
    ledger: Option<&crate::SpawnLedger>,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    let _admission =
        crate::SpawnLedger::admit_optional(ledger).map_err(|e| SandboxError::BwrapUnavailable {
            detail: e.to_string(),
        })?;
    // Keep non-command features available without granting any execution right.
    // A Job Object bounds child lifetime only. Filesystem and network isolation
    // must be established before this implementation can return a command.
    struct DisabledCommands;
    impl Sandbox for DisabledCommands {
        fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, SandboxError> {
            Err(SandboxError::BwrapUnavailable {
                detail: "Windows shell isolation is unavailable. Sandboxed commands are disabled."
                    .into(),
            })
        }
    }
    Ok(Arc::new(DisabledCommands))
}

/// ADR 0021 の承認済みエスカレーション例外として非隔離経路を構築します。
///
/// 呼び出しごとの明示的な審査・承認を経た opt-out 専用です。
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
            program: spec.program,
            args: spec.args,
            cwd: spec.cwd,
            inherit_env: true,
            env,
        })
    }
}

/// bwrap 検出を注入できる、テスト用の非公開シームです。
#[cfg(unix)]
fn compose_with(
    detect: impl FnOnce() -> Result<BwrapSandbox, SandboxError>,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    Ok(Arc::new(detect()?))
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    use super::*;
    use crate::exec::CommandSpec;
    use tempfile::tempdir;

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

    // Given: 失敗する検出シーム / When: サンドボックスを構築する / Then: エラーがそのまま伝播する
    #[test]
    fn stubbed_failure_propagates_fail_closed() {
        let result = compose_with(|| {
            Err(SandboxError::BwrapUnavailable {
                detail: "bwrap の検出に失敗".to_owned(),
            })
        });

        assert!(matches!(result, Err(SandboxError::BwrapUnavailable { .. })));
    }

    // Given: 存在しない bwrap パス / When: 実検出でサンドボックスを構築する / Then: エラーがそのまま伝播する
    #[test]
    fn missing_program_propagates_fail_closed() {
        let result = compose_with(|| {
            BwrapSandbox::detect_with_program(
                Path::new("/nonexistent/bwrap"),
                BwrapConfig::new(PathBuf::from("/workspace")),
            )
        });

        assert!(matches!(result, Err(SandboxError::BwrapUnavailable { .. })));
    }

    // Given: 機能確認を通過する疑似 bwrap / When: 構築してコマンドを包む / Then: プログラムは検出結果を使う
    #[test]
    fn wrap_uses_detected_program() {
        let dir = tempdir().expect("テンポラリディレクトリを作成できるはずです");
        let script = dir.path().join("fake-bwrap");
        fs::write(&script, "#!/bin/sh\nexit 0\n").expect("疑似 bwrap を作成できるはずです");
        // fs::write はハンドルを閉じてから返るため、後続の実行で ETXTBSY にならない。
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
            .expect("疑似 bwrap に実行権限を設定できるはずです");

        let sandbox = compose_with(|| {
            BwrapSandbox::detect_with_program(
                &script,
                BwrapConfig::new(PathBuf::from("/workspace")),
            )
        })
        .expect("サンドボックスを構築できるはずです");
        let wrapped = sandbox
            .wrap(CommandSpec {
                program: "sh".to_owned(),
                args: vec!["-c".to_owned(), "true".to_owned()],
                cwd: None,
                extra_env: Vec::new(),
            })
            .expect("コマンドを包めるはずです");

        assert_eq!(
            wrapped.program,
            script.display().to_string(),
            "ラップ結果のプログラムは検出された bwrap を使うはずです"
        );
    }
}
