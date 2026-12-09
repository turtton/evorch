//! `eval_report` for one replay: its final report and shell executions, read
//! from the record the runner saved, never from the conversation.

use std::path::Path;

use serde_json::{Value, json};
use tools::ToolResult;

use super::{Shared, evaluation_state};
use crate::output::{self, Manifest, PinnedDir};
use crate::replay_evidence::{self, Frame, Loaded, Part};

/// `baseline-N` or `candidate-N`, N counting from 1, in the one spelling the
/// runner names its run directories.
pub(super) fn parse_run(run: &str) -> Result<(&'static str, u32), String> {
    let bad = || {
        format!(
            "run must be baseline-N or candidate-N with N counting from 1 (for example baseline-1), not {}",
            crate::safe::quoted(run)
        )
    };
    let (label, number) = run.split_once('-').ok_or_else(bad)?;
    let label = match label {
        crate::runner::BASELINE => crate::runner::BASELINE,
        crate::runner::CANDIDATE => crate::runner::CANDIDATE,
        _ => return Err(bad()),
    };
    let canonical = !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && !number.starts_with('0');
    let index: u32 = number.parse().map_err(|_| bad())?;
    if !canonical || index == 0 {
        return Err(bad());
    }
    Ok((label, index))
}

/// What `part` of the replay `run` of evaluation `dir` holds.
///
/// # Errors
/// An unknown evaluation, arm or repeat, or an offset the record cannot serve.
pub(super) fn read_run(
    shared: &Shared,
    root: &Path,
    dir: &str,
    run: &str,
    part: Part,
) -> Result<ToolResult, String> {
    let (label, index) = parse_run(run)?;
    // The evaluation directory is opened once, below the evaluation root and
    // without following a link; its manifest, run directory and record are all
    // read through that descriptor, so a replacement of the directory after
    // this point cannot send a read outside the root.
    let pinned = open_evaluation(root, dir)?;
    let dir = pinned.path().to_path_buf();
    let manifest = read_manifest(&pinned)?;
    if !manifest
        .configurations
        .iter()
        .any(|configuration| configuration == label)
        || index > manifest.repeat
    {
        return Err(format!(
            "this evaluation has no run {run}: it has {} with {} repeat(s) each",
            manifest.configurations.join(" and "),
            manifest.repeat
        ));
    }
    let entry = manifest
        .runs
        .iter()
        .find(|entry| entry.label == label && entry.index == index);
    let name = format!("{label}-{index}");
    let state = match entry {
        None => "not_started",
        Some(entry) if entry.finished_at.is_some() => "finished",
        Some(_) => evaluation_state(&shared.groups.running_dirs(), &dir, &manifest),
    };
    let loaded = pinned
        .open_dir("runs")
        .and_then(|runs| runs.open_dir(&name))
        .map(|run_dir| replay_evidence::load(&run_dir));
    let mut value = match loaded {
        Ok(Loaded::Present(evidence)) => replay_evidence::answer(
            &evidence,
            part,
            &Frame {
                dir: &dir.display().to_string(),
                state,
            },
        )?,
        Ok(Loaded::Missing) => unavailable(
            state,
            json!("missing"),
            "no replay-evidence.json was saved for this run: it ran before this record existed, it has not finished, or saving it failed (the run's outcome reason says so). The conversation is not readable through eval tools",
        ),
        Ok(Loaded::Problem { kind, detail }) => unavailable(
            state,
            json!({"problem": kind, "detail": detail}),
            "replay-evidence.json exists but cannot be used; other runs are unaffected",
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => unavailable(
            state,
            json!("missing"),
            "the run directory does not exist yet or was removed",
        ),
        Err(error) => unavailable(
            state,
            json!({"problem": "io", "detail": error.to_string()}),
            "the run directory cannot be opened safely",
        ),
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("dir".into(), json!(dir));
        object.insert("run".into(), json!(name));
        object.entry("state").or_insert_with(|| json!(state));
    }
    Ok(crate::safe::success(&value))
}

/// The evaluation directory `dir` names, which is a direct child of `root`
/// given by its name or by its absolute path, opened without following a link.
fn open_evaluation(root: &Path, dir: &str) -> Result<PinnedDir, String> {
    let given = Path::new(dir);
    let name = if given.is_absolute() {
        let parent = given
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .filter(|parent| parent == root);
        parent.and(given.file_name()).and_then(|name| name.to_str())
    } else {
        given.to_str()
    };
    let name = name
        .filter(|name| {
            !name.is_empty() && !matches!(*name, "." | "..") && !name.contains(['/', '\0'])
        })
        .ok_or_else(|| {
            format!(
                "{} is not an evaluation directory directly under {}",
                crate::safe::quoted(dir),
                root.display()
            )
        })?;
    PinnedDir::open_root(root)
        .and_then(|root| root.open_dir(name))
        .map_err(|error| format!("{}: {error}", root.join(name).display()))
}

/// The manifest of an evaluation held open, a regular file read to its limit.
fn read_manifest(dir: &PinnedDir) -> Result<Manifest, String> {
    use std::io::Read as _;
    let fail = |reason: String| format!("not an evaluation directory: {reason}");
    let file = dir
        .open_regular(output::MANIFEST_FILE)
        .map_err(|error| fail(error.to_string()))?
        .ok_or_else(|| {
            fail(format!(
                "{} is not a regular file",
                dir.join(output::MANIFEST_FILE).display()
            ))
        })?;
    let mut bytes = Vec::new();
    file.take(super::REPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| fail(error.to_string()))?;
    if bytes.len() as u64 > super::REPORT_BYTES {
        return Err(fail(format!(
            "the manifest is over the {} byte limit",
            super::REPORT_BYTES
        )));
    }
    serde_json::from_slice(&bytes).map_err(|error| fail(error.to_string()))
}

fn unavailable(state: &str, evidence: Value, note: &str) -> Value {
    json!({"state": state, "evidence": evidence, "note": note})
}
