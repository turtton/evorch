//! A fake `gh` for tests of the merge review: it answers `pr view N`, `pr checks N` and
//! `pr merge N` from files named after the number, and records each merge it was asked to
//! perform. Every command runs through a directory that holds only `sh` and the fake.
#![allow(dead_code)]

use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
};

use sandbox::{CommandSpec, DirectSandbox, Sandbox, SandboxError, WrappedCommand};
use serde_json::{Value, json};

/// Runs every command through a directory that holds only `sh` and a fake `gh`.
pub struct FakeGhSandbox {
    pub bin: PathBuf,
}

impl Sandbox for FakeGhSandbox {
    fn wrap(&self, mut spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        spec.program = self.bin.join("sh").display().to_string();
        spec.extra_env
            .push(("PATH".into(), self.bin.display().to_string()));
        DirectSandbox::new_unchecked().wrap(spec)
    }

    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Ok(Arc::new(Self {
            bin: self.bin.clone(),
        }))
    }
}

/// The tool as the host's `PATH` names it: a multi-call binary only works under its own name.
pub fn host_tool(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("host PATH"))
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .unwrap_or_else(|| panic!("executable {name} on host PATH"))
}

/// A fake `gh` that answers `pr view N`, `pr checks N` and `pr merge N` from files named after
/// the number, and records each merge it was asked to perform.
pub struct FakeGh {
    dir: tempfile::TempDir,
}

impl FakeGh {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("fake gh directory");
        let sh = host_tool("sh");
        let cat = host_tool("cat");
        symlink(
            std::fs::canonicalize(&sh).expect("resolved shell"),
            dir.path().join("sh"),
        )
        .expect("fixture shell");
        let d = dir.path().display();
        let script = format!(
            r#"#!{sh}
d='{d}'
case "$2" in
  view) {cat} "$d/view-$3.out" || exit 1 ;;
  checks)
    {cat} "$d/checks-$3.out"
    code=0
    if [ -f "$d/checks-$3.exit" ]; then code=$({cat} "$d/checks-$3.exit"); fi
    exit "$code" ;;
  merge) printf '%s\n' "$*" >> "$d/merged"; printf 'merge done' ;;
  comment) printf '%s\n' "$*" >> "$d/comments" ;;
  *) exit 2 ;;
esac
"#,
            sh = sh.display(),
            cat = cat.display(),
        );
        let gh = dir.path().join("gh");
        std::fs::write(&gh, script).expect("fake gh");
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).expect("executable");
        Self { dir }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn view(&self, number: u64, state: &Value) {
        std::fs::write(
            self.path().join(format!("view-{number}.out")),
            format!("{state}\n"),
        )
        .expect("view output");
    }

    pub fn passing_view(&self, number: u64, sha: &str) {
        self.view(
            number,
            &json!({"state": "OPEN", "headRefOid": sha, "isDraft": false,
                "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": ""}),
        );
    }

    pub fn checks(&self, number: u64, body: &str, exit: i32) {
        std::fs::write(self.path().join(format!("checks-{number}.out")), body).expect("checks");
        std::fs::write(
            self.path().join(format!("checks-{number}.exit")),
            exit.to_string(),
        )
        .expect("exit");
    }

    pub fn passing_checks(&self, number: u64) {
        self.checks(
            number,
            "build\tpass\t1m\thttps://ci/1\t\ntest\tpass\t2m\thttps://ci/2\t\nlint\tskipping\t0\thttps://ci/3\t\n",
            0,
        );
    }

    pub fn merges(&self) -> Vec<String> {
        self.log("merged")
    }

    /// The `pr comment` and `issue comment` calls the fake performed.
    pub fn comments(&self) -> Vec<String> {
        self.log("comments")
    }

    /// Adds a `name` beside the fake `gh` that only records its arguments, so a command can be
    /// seen to run, or not, without the real program.
    pub fn add_recorder(&self, name: &str) {
        let script = format!(
            "#!{sh}\nprintf '%s\\n' \"$*\" >> '{log}'\n",
            sh = host_tool("sh").display(),
            log = self.path().join(format!("{name}.log")).display(),
        );
        let path = self.path().join(name);
        std::fs::write(&path, script).expect("recorder");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("executable");
    }

    /// The calls of a recorder added by [`FakeGh::add_recorder`].
    pub fn recorded(&self, name: &str) -> Vec<String> {
        self.log(&format!("{name}.log"))
    }

    fn log(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.path().join(file))
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }
}

pub fn view_command(number: u64) -> String {
    format!("gh pr view {number} --json state,headRefOid,mergeable,mergeStateStatus")
}

pub fn merge_command(number: u64, sha: &str) -> String {
    format!("gh pr merge {number} --squash --match-head-commit {sha}")
}
