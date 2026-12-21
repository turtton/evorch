//! A deterministic Windows shell environment for synthetic executor tests.
use sandbox::{CommandSpec, Sandbox, SandboxError, WrappedCommand};
use std::path::Path;

pub(super) fn environment() -> Vec<(String, String)> {
    let system = windows_security::system_directory().unwrap();
    let windows = system.parent().unwrap().to_str().unwrap();
    vec![
        ("SystemRoot".into(), windows.into()),
        ("WINDIR".into(), windows.into()),
        ("PATH".into(), system.to_str().unwrap().into()),
    ]
}

pub(crate) struct PowerShell;
impl Sandbox for PowerShell {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        assert_eq!(
            Path::new(&spec.program),
            windows_security::system_powershell().unwrap()
        );
        assert!(
            spec.args
                .starts_with(&["-NoLogo".into(), "-NoProfile".into()])
        );
        let mut env = environment();
        env.extend(spec.extra_env);
        Ok(WrappedCommand {
            fds: Default::default(),
            program: spec.program,
            cwd: spec.cwd,
            args: spec.args,
            env,
            inherit_env: false,
        })
    }
}
