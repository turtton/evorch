#[path = "../../sandbox/shared-test-support/platform.rs"]
mod platform;

use std::process::Stdio;

use sandbox::owned::OwnedSession;
use sandbox::upload::UploadBatch;
use sandbox::{CommandSpec, SandboxBoundary, SandboxConfig};

// Given: a browser upload staged at its fixed host location for a run with the default boundary /
// When: a sandboxed shell of that run looks for the staged file and tries to write its directory /
// Then: it can neither see the file nor write there, and the staged bytes are unchanged.
// It runs by default on Linux, where the runtime CI group has bubblewrap; `sandbox-exec` cannot
// nest, so on macOS it runs in the Seatbelt CI job.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "needs the platform sandbox backend"
)]
fn the_default_sandbox_does_not_reach_browser_upload_staging() {
    let workspace = tempfile::tempdir().unwrap();
    let boundary = SandboxBoundary::new(workspace.path().canonicalize().unwrap());
    let sandbox = platform::detect(SandboxConfig::from_boundary(boundary.clone()));
    let mut staged = UploadBatch::new(&boundary.regions()).unwrap();
    staged
        .write("report.txt".as_ref(), b"staged bytes")
        .unwrap();
    assert!(
        std::path::Path::new(&staged.paths()[0]).exists(),
        "the staged file exists on the host, or this check proves nothing"
    );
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
