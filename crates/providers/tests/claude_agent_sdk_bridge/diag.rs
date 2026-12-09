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
const out = openSync("/session/config/.pipe-out.bin", "a");
const inn = openSync("/session/config/.pipe-in.bin", "a");
const child = spawn(process.execPath, [REAL_ENTRY], { stdio: ["pipe", "pipe", "inherit"] });
child.stdout.on("data", (chunk) => {
  DROP_AT_READY
  writeSync(out, chunk);
  process.stdout.write(chunk);
});
process.stdin.on("data", (chunk) => { writeSync(inn, chunk); child.stdin.write(chunk); });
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
                "if (chunk.includes('\"type\":\"ready\"')) { try { unlinkSync(\"/session/auth/.credentials.json\"); } catch {} }",
            ),
        Entry::NoisyAndGone(marker) => format!(
            "process.stderr.write({} + \"\\n\", () => setTimeout(() => process.exit(0), 700));\n",
            json!(marker)
        ),
    };
    let entry_path = dir.join("entry.mjs");
    std::fs::write(&entry_path, entry_source).unwrap();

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
         require(\"node:fs\").appendFileSync(\"/session/config/.cli-starts\", process.pid + \"\\n\");\n{before_cli}\
         const child = spawn({}, process.argv.slice(2), {{ stdio: \"inherit\" }});\n\
         child.on(\"exit\", (code, signal) => process.exit(code ?? (signal ? 137 : 1)));\n",
        json!(real_cli)
    );
    let cli_path = dir.join("claude");
    std::fs::write(&cli_path, wrapper).unwrap();
    std::fs::set_permissions(&cli_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    manifest["entry"] = json!(entry_path);
    manifest["cli"] = json!(cli_path);
    manifest["cli_sha256"] = json!(
        Sha256::digest(std::fs::read(&cli_path).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let ro = manifest["ro_paths"].as_array_mut().unwrap();
    ro.push(json!(dir));
    if let Some(real_dir) = Path::new(&real_entry).parent().and_then(Path::parent) {
        ro.push(json!(real_dir));
    }
    std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
    BridgeBundle::open(dir).expect("the stand-in bundle")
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

/// A `bwrap` that swaps the credential store for `decoy` at the moment the launch asks the
/// sandbox to mount it (an argument that names `/session/auth`), and otherwise is the real one.
/// Whatever was checked before is then not what is mounted.
pub fn swapping_bwrap(dir: &Path, store: &Path, decoy: &Path) -> PathBuf {
    let on_path = |name: &str| {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    };
    let real = on_path("bwrap").unwrap_or_else(|| {
        PathBuf::from("/nix/store/lqndphylsxqwbwm804n473pb4sqb98sh-bubblewrap-0.11.2/bin/bwrap")
    });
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
