//! The fixture accepts only the two test commands. No shell ever sees
//! the simulated merge, and failing review cannot start a real gh.
use super::*;

pub(super) const PROGRAM: &str = env!("CARGO_BIN_EXE_comment-checker-test-fixture");

pub(super) fn reviewed(text: &str, interactive: bool) -> String {
    let mode = if interactive {
        "(interactive ConPTY)"
    } else {
        "-NonInteractive"
    };
    format!(
        "# Windows PowerShell -NoProfile {mode}\n[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n{text}"
    )
}

pub(super) fn wrap(spec: CommandSpec, root: Option<&Path>) -> Result<WrappedCommand, SandboxError> {
    let invalid = || SandboxError::InvalidSpec {
        detail: "unexpected Windows test command".into(),
    };
    let (text, flags) = spec.args.split_last().ok_or_else(invalid)?;
    if windows_security::system_powershell().unwrap() != Path::new(&spec.program)
        || !spec.extra_env.is_empty()
    {
        return Err(invalid());
    }
    let interactive = flags == ["-NoLogo", "-NoProfile", "-Command"];
    if !interactive && flags != ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"] {
        return Err(invalid());
    }
    let Some(root) = root else {
        if text != &reviewed("[Console]::WriteLine($PWD.Path)", false)
            && text != &reviewed("[Console]::ReadLine()", false)
            && text != &reviewed("echo ordinary", true)
            && text != "printf network"
            && text != "printf denied"
            && text != "echo ordinary"
        {
            return Err(invalid());
        }
        let mut wrapped = DirectSandbox::new_unchecked().wrap(spec)?;
        let system = windows_security::system_directory().unwrap();
        let windows = system.parent().unwrap().to_str().unwrap();
        wrapped.env = vec![
            ("SystemRoot".into(), windows.into()),
            ("WINDIR".into(), windows.into()),
            ("PATH".into(), system.to_str().unwrap().into()),
        ];
        return Ok(wrapped);
    };
    let sha = "a".repeat(40);
    let full = format!("gh pr merge 123 --repo owner/repo --squash --match-head-commit {sha}");
    let command = if !interactive && text == "gh pr merge 123" {
        text.as_str()
    } else if text == &reviewed(&full, interactive) {
        text.strip_prefix(&reviewed("", interactive))
            .ok_or_else(invalid)?
    } else {
        return Err(invalid());
    };
    let mut args = vec!["--record-merge-fixture".to_owned()];
    args.extend(command.split_ascii_whitespace().skip(1).map(str::to_owned));
    assert!(Path::new(PROGRAM).is_absolute());
    Ok(WrappedCommand {
        program: PROGRAM.into(),
        args,
        cwd: Some(root.to_owned()),
        env: Vec::new(),
        inherit_env: false,
    })
}
