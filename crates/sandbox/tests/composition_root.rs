//! 本番用コンポジションルートによる、プラットフォームのサンドボックスでの構築を検証します。

#[path = "../shared-test-support/platform.rs"]
mod platform;

use platform::{Backend, CONTRACT};
use sandbox::{CommandSpec, SandboxConfig, production_sandbox};

// Given: このプラットフォームのサンドボックスが利用できる / When: 本番用コンポジションルートで構築する /
// Then: コマンドをこのプラットフォームの backend (Linux は bwrap、macOS は sandbox-exec) で包める
#[ignore = "needs the platform sandbox backend"]
#[test]
fn production_sandbox_constructs_with_the_platform_backend() {
    let workspace = platform::Workspace::new();
    let sandbox = production_sandbox(SandboxConfig::new(workspace.path().to_path_buf()))
        .expect("本番用サンドボックスを構築できるはずです");
    let wrapped = sandbox
        .wrap(CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです");

    let launcher = match CONTRACT.backend {
        Backend::Bubblewrap => "bwrap",
        Backend::Seatbelt => "sandbox-exec",
    };
    assert!(
        wrapped.program.ends_with(launcher)
            || wrapped.args.iter().any(|arg| arg.ends_with(launcher)),
        "ラップ結果は {launcher} を起動するはずです: {} {:?}",
        wrapped.program,
        wrapped.args
    );
}
