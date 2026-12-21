//! Native dependencies for the shared executor tests. Resolve Windows
//! PowerShell and Git from their installations, independently of PATH.
use sandbox::{CommandSpec, Sandbox, SandboxError, WrappedCommand};
use std::path::{Path, PathBuf};
use windows_security::installation::MachineGit;

fn environment() -> Vec<(String, String)> {
    let system = windows_security::system_directory().unwrap();
    let windows = system.parent().unwrap().to_str().unwrap();
    vec![
        ("SystemRoot".into(), windows.into()),
        ("WINDIR".into(), windows.into()),
        ("PATH".into(), system.to_str().unwrap().into()),
    ]
}

pub(super) struct PowerShell;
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
            program: spec.program,
            cwd: spec.cwd,
            args: spec.args,
            env,
            inherit_env: false,
        })
    }
}

pub(super) struct Repository {
    git: MachineGit,
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Repository {
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let root = temp.path().join("repository");
        windows_security::create_private(&root).unwrap();
        let repo = Self {
            git: MachineGit::pin().unwrap(),
            _temp: temp,
            root,
        };
        repo.run(&["init", "--template="]);
        repo
    }

    pub(super) fn path(&self) -> &Path {
        &self.root
    }

    pub(super) fn stage(&self) {
        self.run(&["add", "--", "sample.txt"]);
    }

    fn env(&self) -> Vec<(String, String)> {
        let mut env = environment();
        env.extend([
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                self.root.join("empty").to_str().unwrap().into(),
            ),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_PAGER".into(), "cat".into()),
            ("HOME".into(), self.root.to_str().unwrap().into()),
        ]);
        env
    }

    fn run(&self, arguments: &[&str]) {
        let output = std::process::Command::new(self.git.path())
            .env_clear()
            .envs(self.env())
            .current_dir(&self.root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

impl Sandbox for Repository {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        if spec.program != "git" {
            return PowerShell.wrap(spec);
        }
        assert_eq!(spec.args, ["diff"]);
        assert_eq!(spec.cwd.as_deref(), Some(self.path()));
        Ok(WrappedCommand {
            program: self.git.path().to_str().unwrap().into(),
            args: spec.args,
            env: self.env(),
            cwd: spec.cwd,
            inherit_env: false,
        })
    }
}
