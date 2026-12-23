//! Helpers of the diagnostics tests (R3-DIAG-6), shared by the launcher tests and the
//! product-path tests (`#[path]`): stand-in bundles that put an identifying value on a real
//! stderr and keep the raw bytes of both pipe directions, and a scan of a directory tree that
//! cannot silently skip a part of it.
#![allow(dead_code)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use providers::provider::claude_agent_sdk::{BridgeBundle, BridgeSession};
use serde_json::{Value, json};

use super::{profile::unique, tree};

/// What a scan of a directory tree saw: how many entries of each kind, and which files (by
/// path below the root) hold one of the secrets. A symlink is never followed: it is counted,
/// and the text of its target is looked at.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub files: usize,
    pub symlinks: usize,
    pub directories: usize,
    pub others: usize,
    pub fixtures: usize,
    pub hits: Vec<String>,
}

/// Reads every entry below `root` for `secrets`. Anything that cannot be listed, typed or read
/// is an error, never a skipped entry: a scan that could not see a part of the tree proves
/// nothing about it. `fixtures` are files of the test's own apparatus (named exactly), which are
/// counted and left out.
pub fn scan_tree(root: &Path, secrets: &[String], fixtures: &[PathBuf]) -> Result<Scan, String> {
    let mut scan = Scan::default();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let listing = std::fs::read_dir(&dir)
            .map_err(|e| format!("cannot list {}: {:?}", dir.display(), e.kind()))?;
        for entry in listing {
            let entry = entry.map_err(|e| {
                format!("cannot read an entry of {}: {:?}", dir.display(), e.kind())
            })?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| format!("cannot type {}: {:?}", path.display(), e.kind()))?;
            let text = if kind.is_symlink() {
                scan.symlinks += 1;
                let target = std::fs::read_link(&path)
                    .map_err(|e| format!("cannot read link {}: {:?}", path.display(), e.kind()))?;
                target.to_string_lossy().into_owned()
            } else if kind.is_dir() {
                scan.directories += 1;
                pending.push(path);
                continue;
            } else if kind.is_file() {
                if fixtures.contains(&path) {
                    scan.fixtures += 1;
                    continue;
                }
                scan.files += 1;
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("cannot read {}: {:?}", path.display(), e.kind()))?;
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                scan.others += 1;
                continue;
            };
            if secrets.iter().any(|secret| text.contains(secret.as_str())) {
                let below = path.strip_prefix(root).unwrap_or(&path);
                scan.hits.push(below.display().to_string());
            }
        }
    }
    scan.hits.sort();
    Ok(scan)
}

// ---- stand-in bundles for the diagnostics tests (R3-DIAG) ---------------------------------
//
// The real bundle's Node, loader and read-only closure are reused (as in the bridge suite's
// `old_bridge_bundle`); only the entry point and the "CLI" are small files of a directory of
// their own, so the product's `open`, isolation and protocol are untouched.

/// Where the tee entry keeps the raw bytes of the two pipes (inside the run's own directory,
/// which the host sees as `<run>/config`).
pub const TEE_OUT: &str = ".pipe-out.bin";
pub const TEE_IN: &str = ".pipe-in.bin";

pub const TEE_ENTRY: &str = r#"
import { spawn } from "node:child_process";
import { openSync, writeSync, unlinkSync } from "node:fs";
import { join } from "node:path";
// The run's config directory and store are what the `start` or `login` frame names: the mount
// points on Linux, real paths on macOS. Both directions are held until that frame has passed.
let out = null, inn = null, authDir = null;
const held = { out: [], inn: [] };
let seen = Buffer.alloc(0);
const learn = (chunk) => {
  seen = Buffer.concat([seen, chunk]);
  while (out === null && seen.length >= 4 && seen.length >= 4 + seen.readUInt32BE(0)) {
    const length = seen.readUInt32BE(0);
    const frame = JSON.parse(seen.subarray(4, 4 + length).toString("utf8"));
    seen = seen.subarray(4 + length);
    if (frame.type !== "start" && frame.type !== "login") continue;
    authDir = frame.auth?.dir ?? null;
    out = openSync(join(frame.config_dir, ".pipe-out.bin"), "a");
    inn = openSync(join(frame.config_dir, ".pipe-in.bin"), "a");
    for (const part of held.out) writeSync(out, part);
    for (const part of held.inn) writeSync(inn, part);
  }
};
const keep = (which, chunk) => {
  const fd = which === "out" ? out : inn;
  if (fd === null) held[which].push(chunk);
  else writeSync(fd, chunk);
};
const child = spawn(process.execPath, [REAL_ENTRY], { stdio: ["pipe", "pipe", "inherit"] });
child.stdout.on("data", (chunk) => {
  DROP_AT_READY
  keep("out", chunk);
  process.stdout.write(chunk);
});
process.stdin.on("data", (chunk) => {
  if (out === null) learn(chunk);
  keep("inn", chunk);
  child.stdin.write(chunk);
});
process.stdin.on("end", () => child.stdin.end());
child.on("close", (code) => process.exit(code ?? 1));
"#;

/// What the stand-in "CLI" does before it hands over to the real one.
pub enum Cli<'a> {
    /// Hand over at once.
    PassThrough,
    /// Publish a new credential inode after the host captured the generation for this start.
    ReplaceCredential,
    /// Write this marker to stderr first (the real Claude Code's stderr is what a failure
    /// would carry; the stand-in puts an identifying value there).
    Stderr(&'a str),
}

/// What the stand-in entry point is.
pub enum Entry<'a> {
    /// The real bridge, with both pipes copied to files of the run's config directory.
    Tee,
    /// The same, and the credential file of the store is removed at the moment the ready frame
    /// passes, before the host has read it.
    TeeThenCredentialGone,
    /// A bridge that writes this marker to its own stderr and closes its stdout shortly
    /// after the write has been delivered.
    NoisyAndGone(&'a str),
}

pub fn stand_in_bundle(dir: &Path, entry: Entry<'_>, cli: Cli<'_>) -> BridgeBundle {
    use sha2::{Digest, Sha256};
    let real = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect("the bundle");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(Path::new(&real).join("bundle.json")).unwrap())
            .unwrap();
    let real_entry = manifest["entry"].as_str().unwrap().to_owned();
    let real_cli = manifest["cli"].as_str().unwrap().to_owned();
    let node = manifest["node"].as_str().unwrap().to_owned();

    let entry_source = match entry {
        Entry::Tee => TEE_ENTRY
            .replace("REAL_ENTRY", &json!(real_entry).to_string())
            .replace("DROP_AT_READY", ""),
        Entry::TeeThenCredentialGone => TEE_ENTRY
            .replace("REAL_ENTRY", &json!(real_entry).to_string())
            .replace(
                "DROP_AT_READY",
                "if (chunk.includes('\"type\":\"ready\"')) { try { if (authDir !== null) unlinkSync(join(authDir, \".credentials.json\")); } catch {} }",
            ),
        Entry::NoisyAndGone(marker) => format!(
            "process.stderr.write({} + \"\\n\", () => setTimeout(() => process.exit(0), 700));\n",
            json!(marker)
        ),
    };
    let entry_path = dir.join("entry.mjs");
    std::fs::write(&entry_path, entry_source).unwrap();

    // On macOS the product profile lets the bridge execute only the bundle's CLI (ADR 0053 D4),
    // so a wrapper there could not start the real, native CLI: the bundle keeps the real one.
    let wraps = !cfg!(target_os = "macos");
    assert!(
        wraps || matches!(cli, Cli::PassThrough),
        "a stand-in CLI cannot run under the macOS exec allowlist"
    );
    let before_cli = match cli {
        Cli::PassThrough => String::new(),
        Cli::ReplaceCredential => r#"
const { randomBytes } = require("node:crypto");
const { readFileSync, renameSync, writeFileSync } = require("node:fs");
const file = process.env.CLAUDE_SECURESTORAGE_CONFIG_DIR + "/.credentials.json";
const tmp = file + ".tmp." + randomBytes(4).toString("hex");
writeFileSync(tmp, readFileSync(file), { mode: 0o600, flag: "wx" });
renameSync(tmp, file);
"#
        .to_owned(),
        Cli::Stderr(marker) => format!("process.stderr.write({} + \"\\n\");\n", json!(marker)),
    };
    let wrapper = format!(
        "#!{node}\nconst {{ spawn }} = require(\"node:child_process\");\n\
         require(\"node:fs\").appendFileSync(process.env.CLAUDE_CONFIG_DIR + \"/.cli-starts\", process.pid + \"\\n\");\n{before_cli}\
         const child = spawn({}, process.argv.slice(2), {{ stdio: \"inherit\" }});\n\
         child.on(\"exit\", (code, signal) => process.exit(code ?? (signal ? 137 : 1)));\n",
        json!(real_cli)
    );
    manifest["entry"] = json!(entry_path);
    if wraps {
        let cli_path = dir.join("claude");
        std::fs::write(&cli_path, wrapper).unwrap();
        std::fs::set_permissions(&cli_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        manifest["cli"] = json!(cli_path);
        manifest["cli_sha256"] = json!(
            Sha256::digest(std::fs::read(&cli_path).unwrap())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
    } else {
        let cli_path = dir.join("claude");
        let shared = shared_cli_copy(
            Path::new(&real_cli),
            manifest["cli_sha256"].as_str().unwrap(),
        );
        std::fs::hard_link(&shared, &cli_path).unwrap();
        manifest["cli"] = json!(cli_path);
    }
    crate::mock::copy_standin(&mut manifest, dir);
    let ro = manifest["ro_paths"].as_array_mut().unwrap();
    ro.push(json!(dir));
    if let Some(real_dir) = Path::new(&real_entry).parent().and_then(Path::parent) {
        ro.push(json!(real_dir));
    }
    std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
    BridgeBundle::open(dir).expect("the stand-in bundle")
}

/// One copy of the native CLI per digest in the temporary directory, shared by the test processes
/// (each of which makes its own stand-in bundle): a bundle must hold its CLI, and the CLI is too
/// large to copy for every test. A copy is published whole, by rename, so a reader never sees
/// part of one.
fn shared_cli_copy(real: &Path, digest: &str) -> PathBuf {
    let shared = std::env::temp_dir().join(format!("evorch-test-cli-{digest}"));
    if !shared.exists() {
        let partial = std::env::temp_dir().join(format!("{}.{}", unique("cli"), digest));
        std::fs::copy(real, &partial).unwrap();
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::rename(&partial, &shared).unwrap();
    }
    shared
}

/// The process IDs (in the sandbox's namespace) of the Claude Code launches this run's stand-in
/// recorded, one per start, in the config directory `config`.
pub fn cli_starts(config: &Path) -> Vec<String> {
    std::fs::read_to_string(config.join(".cli-starts"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(target_os = "linux")]
/// A `bwrap` that swaps the credential store for `decoy` at the moment the launch asks the
/// sandbox to mount it (an argument that names `/session/auth`), and otherwise is the real one.
/// Whatever was checked before is then not what is mounted.
pub fn swapping_bwrap(dir: &Path, store: &Path, decoy: &Path) -> PathBuf {
    let real = real_bwrap();
    // The launcher starts bwrap with an empty environment: every program is named in full.
    let mv = on_path("mv").expect("mv");
    let script = dir.join("bwrap");
    let text = format!(
        "#!/bin/sh\nfor argument in \"$@\"; do\n  if [ \"$argument\" = /session/auth ]; then\n    {mv} \"{store}\" \"{store}.moved\" && {mv} \"{decoy}\" \"{store}\"\n  fi\ndone\nexec \"{real}\" \"$@\"\n",
        mv = mv.display(),
        store = store.display(),
        decoy = decoy.display(),
        real = real.display(),
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(target_os = "linux")]
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(target_os = "linux")]
fn real_bwrap() -> PathBuf {
    on_path("bwrap").unwrap_or_else(|| {
        PathBuf::from("/nix/store/lqndphylsxqwbwm804n473pb4sqb98sh-bubblewrap-0.11.2/bin/bwrap")
    })
}

/// A process of a launch that is outside the process group the guard kills, made by a `bwrap`
/// wrapper just before it runs the real one, and kept alive by the test until it lets go.
///
/// The race of #1888 is between the end of such a process (the namespace's processes of the
/// real launch are outside the group, too, and stop a moment after the group kill) and the
/// removal of the area they write to. That moment is below a millisecond and cannot be held
/// open from a test, so this makes the same situation with a member of the tree that outlives
/// the group kill and ends on an event the test holds: its holder (`hold`, a FIFO the test
/// keeps open for writing) is closed.
///
/// The wrapper acts only for the launch whose `--bind` source is `check_config`, and hands the
/// helper's `/proc/self/stat` to the test through `ready` (a FIFO the wrapper reads) before it
/// runs bwrap. So when `report` is readable the helper has called `setsid()`, has `hold` open
/// for reading, and is a direct child of the wrapper (which becomes bwrap by `exec`, and is the
/// root of the tree the host takes). Nothing is waited for by time.
#[cfg(target_os = "linux")]
pub struct Lingering {
    holder: std::fs::File,
    report: PathBuf,
    bwrap: PathBuf,
}

#[cfg(target_os = "linux")]
/// The helper of a [`Lingering`] as it recorded itself.
#[derive(Debug, Clone, Copy)]
pub struct Helper {
    /// The wrapper (the root of the launch's tree once it runs bwrap).
    pub wrapper: u32,
    pub pid: u32,
    pub ppid: u32,
    pub sid: u32,
    /// `/proc/<pid>/stat` field 22, to tell the helper from a process that reused its PID.
    pub start: u64,
}

#[cfg(target_os = "linux")]
impl Lingering {
    /// `aux` is a private directory of the test, apart from the run's; `check_config` is the host
    /// path of the config directory of the check (`<run>/session/v/config`), the source of the
    /// `--bind` that only the check's launch has.
    pub fn new(aux: &Path, check_config: &Path) -> Self {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let (hold, ready, report) = (aux.join("hold"), aux.join("ready"), aux.join("report"));
        for fifo in [&hold, &ready] {
            mkfifoat(CWD, fifo, Mode::RUSR | Mode::WUSR).expect("mkfifo");
        }
        // Read-write: the open does not wait for a reader, and the helper's own read-only open
        // finds a writer. The descriptor is close-on-exec, so no child of the test inherits it.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&hold)
            .expect("open the hold fifo");
        let real = real_bwrap();
        // The launcher starts bwrap with an empty environment: every program is named in full.
        let setsid = on_path("setsid").expect("setsid");
        let wrapper = aux.join("bwrap");
        let text = format!(
            "#!/bin/sh\n\
             for argument in \"$@\"; do\n\
             \x20 if [ \"$argument\" = \"{check}\" ]; then\n\
             \x20   \"{setsid}\" /bin/sh -c 'read -r stat </proc/self/stat && printf \"%s\\n\" \"$stat\" && exec >/dev/null && read -r _ <&3' lingering >\"{ready}\" 3<\"{hold}\" </dev/null 2>/dev/null &\n\
             \x20   read -r record <\"{ready}\" || exit 97\n\
             \x20   printf '%s %s\\n' \"$$\" \"$record\" >\"{report}\" || exit 97\n\
             \x20   break\n\
             \x20 fi\n\
             done\n\
             exec \"{real}\" \"$@\"\n",
            check = check_config.display(),
            setsid = setsid.display(),
            ready = ready.display(),
            hold = hold.display(),
            report = report.display(),
            real = real.display(),
        );
        std::fs::write(&wrapper, text).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            holder,
            report,
            bwrap: wrapper,
        }
    }

    /// The program to launch the sandbox with.
    pub fn bwrap(&self) -> PathBuf {
        self.bwrap.clone()
    }

    /// What the helper recorded. A missing record is a failure of the test, never an empty one.
    pub fn report(&self) -> Helper {
        let text = std::fs::read_to_string(&self.report)
            .unwrap_or_else(|e| panic!("the helper's record is not readable: {e}"));
        let (wrapper, stat) = text
            .trim_end()
            .split_once(' ')
            .unwrap_or_else(|| panic!("the helper's record is malformed: {text:?}"));
        let pid = stat.split(' ').next().unwrap();
        // The command name can hold spaces and parentheses: the fields count from the last ')'.
        let after = &stat[stat.rfind(')').expect("the stat has a command name") + 1..];
        let fields: Vec<&str> = after.split_whitespace().collect();
        // `fields[0]` is stat field 3 (the state).
        let field = |number: usize| fields[number - 3];
        Helper {
            wrapper: wrapper.parse().unwrap(),
            pid: pid.parse().unwrap(),
            ppid: field(4).parse().unwrap(),
            sid: field(6).parse().unwrap(),
            start: field(22).parse().unwrap(),
        }
    }

    /// Whether the helper still runs: its `stat` is there with the same start time, and it is
    /// not a zombie or dead.
    pub fn runs(&self, helper: &Helper) -> bool {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{}/stat", helper.pid)) else {
            return false;
        };
        let Some(close) = text.rfind(')') else {
            return false;
        };
        let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
        let state = fields.first().copied().unwrap_or("X");
        let start: Option<u64> = fields.get(19).and_then(|s| s.parse().ok());
        start == Some(helper.start) && !matches!(state, "Z" | "X" | "x")
    }

    /// Lets the helper go: it ends when the hold is closed.
    pub fn release(self) {
        drop(self.holder);
    }
}

/// A marker of the kind a failing child could print: made now, so no source file holds it.
pub fn marker(kind: &str) -> String {
    unique(&format!("marker-{kind}"))
}

pub fn kill_claude(session: &BridgeSession) {
    let mut killed = 0;
    for process in tree::tree(session.host_pid().expect("host pid")) {
        if process.comm == "claude" {
            let status = std::process::Command::new("kill")
                .args(["-9", &process.pid.to_string()])
                .status()
                .unwrap();
            assert!(status.success());
            killed += 1;
        }
    }
    assert!(killed >= 1, "no Claude Code process was found to end");
}

/// The raw bytes of one pipe direction as the tee entry kept them. A file that is missing or
/// cannot be read is a failure of the test, never an empty record.
pub fn tee_bytes(run: &Path, name: &str) -> Vec<u8> {
    let path = run.join("config").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("the tee file {name} is not readable: {e}"))
}

pub fn contains(haystack: &[u8], needle: &str) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
}
/// Ends every Claude Code of the trees the ledger has a leader for (the product client's own
/// sessions, which the test holds no handle of).
pub fn kill_claude_of_ledger(ledger: &sandbox::SpawnLedger) {
    let mut killed = 0;
    for child in ledger.children() {
        let Some(leader) = child.leader else { continue };
        for process in tree::tree(u32::try_from(leader).unwrap()) {
            if process.comm == "claude" {
                let status = std::process::Command::new("kill")
                    .args(["-9", &process.pid.to_string()])
                    .status()
                    .unwrap();
                assert!(status.success());
                killed += 1;
            }
        }
    }
    assert!(killed >= 1, "no Claude Code process was found to end");
}
