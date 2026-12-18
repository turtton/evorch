//! A fake `gh` for the owned-repository pass: records how it was started, answers the two
//! ownership calls from files, and can be held at a named call by a pair of FIFOs so a test
//! waits for events rather than for time.
#![allow(dead_code)]

use std::{
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub const USER_JSON: &str = r#"{"login":"Owner"}"#;
pub const OWN_REPO_JSON: &str =
    r#"{"full_name":"owner/repo","owner":{"login":"owner","type":"User"}}"#;

pub struct FakeGh {
    dir: tempfile::TempDir,
}

/// One recorded start of the fake.
pub struct Call {
    pub argv: Vec<String>,
    pub pwd: String,
    /// `env -0` of the process, as raw bytes.
    pub env: Vec<u8>,
}

fn find_in_path(name: &str) -> PathBuf {
    let search = std::env::var_os("PATH").expect("search path");
    std::env::split_paths(&search)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| panic!("{name} in PATH"))
}

impl FakeGh {
    pub fn new(user: &str, repo: &str) -> Self {
        let dir = tempfile::tempdir().expect("fake gh directory");
        // Nix sandboxes provide no /bin/sh: bake in the interpreter that is on PATH.
        let sh = std::fs::canonicalize(find_in_path("sh")).expect("sh");
        let d = dir.path().display();
        let script = format!(
            r#"#!{sh}
d='{d}'
n=$(cat "$d/n" 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > "$d/n"
printf '%s\0' "$@" > "$d/$n.argv"
pwd > "$d/$n.pwd"
env -0 > "$d/$n.env"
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
        let fake = Self { dir };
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

    /// A PATH that finds this `gh` first and the host's tools after it.
    pub fn path(&self) -> String {
        let inherited = std::env::var("PATH").expect("search path");
        format!("{}:{inherited}", self.dir().display())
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

pub struct Hold {
    entered: PathBuf,
    release: PathBuf,
}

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
