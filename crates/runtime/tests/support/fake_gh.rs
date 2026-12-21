//! A fake `gh` for the owned-repository pass: records how it was started, answers the two
//! ownership calls from files, and can be held at a named call by a pair of FIFOs so a test
//! waits for events rather than for time.
#![allow(dead_code)]

#[cfg(unix)]
use std::{
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub const USER_JSON: &str = r#"{"login":"Owner"}"#;
pub const OWN_REPO_JSON: &str =
    r#"{"full_name":"owner/repo","owner":{"login":"owner","type":"User"}}"#;

/// Programs the fake and its mode scripts run. The fixture's `PATH` is built from the
/// directories of exactly these, never from the whole host `PATH`.
#[cfg(unix)]
const TOOLS: [&str; 6] = ["sh", "cat", "env", "head", "tr", "sha256sum"];

/// Variables whose values are safe to record and to print. Nothing else of the environment
/// is stored in clear: the real environment can hold credentials.
#[cfg(unix)]
const SAFE_VARIABLES: [&str; 3] = ["PATH", "GH_HOST", "GH_TELEMETRY"];

#[cfg(unix)]
pub struct FakeGh {
    dir: tempfile::TempDir,
    path: String,
}

/// One recorded start of the fake.
#[cfg(unix)]
pub struct Call {
    pub argv: Vec<String>,
    pub pwd: String,
    /// SHA-256 of the process's `env -0`: equal digests mean equal environments.
    pub env_digest: String,
    /// The [`SAFE_VARIABLES`] that were set, as `(name, value)`.
    pub safe: Vec<(String, String)>,
    /// `env -0` of the process as raw bytes. Empty unless [`FakeGh::record_environment`]
    /// was called, which is only for tests that start the fake with a synthetic environment.
    pub env: Vec<u8>,
}

#[cfg(unix)]
impl Call {
    pub fn var(&self, name: &str) -> Option<&str> {
        self.safe
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

#[cfg(unix)]
fn find_in_path(name: &str) -> PathBuf {
    let search = std::env::var_os("PATH").expect("search path");
    std::env::split_paths(&search)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| panic!("{name} in PATH"))
}

#[cfg(unix)]
impl FakeGh {
    pub fn new(user: &str, repo: &str) -> Self {
        let dir = tempfile::tempdir().expect("fake gh directory");
        // Nix sandboxes provide no /bin/sh: bake in the interpreter that is on PATH.
        let sh = std::fs::canonicalize(find_in_path("sh")).expect("sh");
        let d = dir.path().display();
        let mut dirs: Vec<String> = Vec::new();
        for tool in TOOLS {
            let found = find_in_path(tool);
            let parent = found
                .parent()
                .expect("tool directory")
                .display()
                .to_string();
            if !dirs.contains(&parent) {
                dirs.push(parent);
            }
        }
        let path = std::iter::once(d.to_string())
            .chain(dirs)
            .collect::<Vec<_>>()
            .join(":");
        let mut safe = String::new();
        for name in SAFE_VARIABLES {
            safe.push_str(&format!(
                "  if [ \"${{{name}+set}}\" ]; then printf '%s\\n' \"{name}=${name}\"; fi\n"
            ));
        }
        let script = format!(
            r#"#!{sh}
d='{d}'
n=$(cat "$d/n" 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > "$d/n"
printf '%s\0' "$@" > "$d/$n.argv"
pwd > "$d/$n.pwd"
env -0 | sha256sum > "$d/$n.digest"
{{
{safe}}} > "$d/$n.safe"
if [ -f "$d/record-env" ]; then env -0 > "$d/$n.env"; fi
if [ -p "$d/entered-$n" ]; then
  echo > "$d/entered-$n"
  read -r _ < "$d/release-$n"
fi
if [ -f "$d/mode-$n" ]; then . "$d/mode-$n"; fi
case "$*" in
  *"api --hostname github.com user") cat "$d/user.json" ;;
  *"api --hostname github.com repos/"*) cat "$d/repo.json" ;;
  *) printf 'https://github.com/owner/repo/issues/1\n' ;;
esac
"#,
            sh = sh.display()
        );
        let gh = dir.path().join("gh");
        std::fs::write(&gh, script).expect("script");
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).expect("mode");
        let fake = Self { dir, path };
        fake.set_user(user);
        fake.set_repo(repo);
        fake
    }

    pub fn owned() -> Self {
        Self::new(USER_JSON, OWN_REPO_JSON)
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn set_user(&self, json: &str) {
        std::fs::write(self.dir().join("user.json"), json).expect("user.json");
    }

    pub fn set_repo(&self, json: &str) {
        std::fs::write(self.dir().join("repo.json"), json).expect("repo.json");
    }

    /// Shell code sourced by the `n`th start, before it answers.
    pub fn set_mode(&self, n: usize, code: &str) {
        std::fs::write(self.dir().join(format!("mode-{n}")), code).expect("mode file");
    }

    /// A PATH of absolute directories only: this `gh` first, then the tools it runs.
    pub fn path(&self) -> String {
        self.path.clone()
    }

    /// Makes every later start also store its whole environment in clear. Only for tests
    /// whose environment is synthetic.
    pub fn record_environment(&self) {
        std::fs::write(self.dir().join("record-env"), "").expect("record-env");
    }

    pub fn call_count(&self) -> usize {
        std::fs::read_to_string(self.dir().join("n"))
            .map(|n| n.trim().parse().expect("count"))
            .unwrap_or(0)
    }

    /// Whether any start was the final command rather than an `api` probe.
    pub fn ran_a_write(&self) -> bool {
        self.calls()
            .iter()
            .any(|call| call.argv.first().is_some_and(|first| first != "api"))
    }

    pub fn calls(&self) -> Vec<Call> {
        (1..=self.call_count())
            .map(|n| {
                let argv = std::fs::read(self.dir().join(format!("{n}.argv"))).unwrap_or_default();
                Call {
                    argv: argv
                        .split(|byte| *byte == 0)
                        .filter(|word| !word.is_empty())
                        .map(|word| String::from_utf8_lossy(word).into_owned())
                        .collect(),
                    pwd: std::fs::read_to_string(self.dir().join(format!("{n}.pwd")))
                        .unwrap_or_default()
                        .trim_end()
                        .to_owned(),
                    env_digest: std::fs::read_to_string(self.dir().join(format!("{n}.digest")))
                        .unwrap_or_default()
                        .trim_end()
                        .to_owned(),
                    safe: std::fs::read_to_string(self.dir().join(format!("{n}.safe")))
                        .unwrap_or_default()
                        .lines()
                        .filter_map(|line| line.split_once('='))
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect(),
                    env: std::fs::read(self.dir().join(format!("{n}.env"))).unwrap_or_default(),
                }
            })
            .collect()
    }

    /// Holds the `n`th start at its entry until [`Hold::release`]. Call before it starts.
    pub fn hold(&self, n: usize) -> Hold {
        for name in ["entered", "release"] {
            let fifo = self.dir().join(format!("{name}-{n}"));
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success());
        }
        Hold {
            entered: self.dir().join(format!("entered-{n}")),
            release: self.dir().join(format!("release-{n}")),
        }
    }
}

#[cfg(unix)]
pub struct Hold {
    entered: PathBuf,
    release: PathBuf,
}

#[cfg(unix)]
impl Hold {
    /// Returns once the held start has run its recording and is waiting.
    pub async fn entered(&self) {
        let path = self.entered.clone();
        tokio::task::spawn_blocking(move || {
            let mut sink = Vec::new();
            std::fs::File::open(path)
                .expect("entered fifo")
                .read_to_end(&mut sink)
                .expect("entered signal");
        })
        .await
        .expect("entered task");
    }

    /// Lets the held start continue. Only valid while it is still waiting.
    pub async fn release(&self) {
        let path = self.release.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("release fifo")
                .write_all(b"go\n")
                .expect("release signal");
        })
        .await
        .expect("release task");
    }
}
