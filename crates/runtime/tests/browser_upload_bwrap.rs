#![cfg(target_os = "linux")]

use std::process::Stdio;

use sandbox::owned::OwnedSession;
use sandbox::upload::UploadBatch;
use sandbox::{BwrapSandbox, CommandSpec, Sandbox, SandboxBoundary, SandboxConfig};

#[test]
fn default_bwrap_does_not_mount_browser_upload_staging() {
    let workspace = tempfile::tempdir().unwrap();
    let boundary = SandboxBoundary::new(workspace.path().canonicalize().unwrap());
    let sandbox = match BwrapSandbox::detect(SandboxConfig::from_boundary(boundary.clone())) {
        Ok(sandbox) => sandbox,
        Err(error) => {
            assert!(
                std::env::var_os("EVORCH_REQUIRE_BWRAP").is_none(),
                "EVORCH_REQUIRE_BWRAP: {error}"
            );
            eprintln!("SKIP: bwrap unavailable: {error}");
            return;
        }
    };
    let mut staged = UploadBatch::new(&boundary.regions()).unwrap();
    staged
        .write("report.txt".as_ref(), b"staged bytes")
        .unwrap();
    let command = sandbox
        .wrap(CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"test ! -e "$1" && test ! -w "${1%/*}""#.into(),
                "upload-staging-check".into(),
                staged.paths()[0].clone(),
            ],
            cwd: None,
            extra_env: Vec::new(),
        })
        .unwrap();
    let mut command = command.to_owned_command();
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = OwnedSession::spawn_owned(
        None,
        sandbox::ChildKind::Other,
        Some("upload-staging-check"),
        &mut command,
    )
    .and_then(|session| session.output(None))
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&staged.paths()[0]).unwrap(), b"staged bytes");
}
