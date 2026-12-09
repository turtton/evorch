//! `eval_report` for one replay: its final report and shell executions, read
//! from the record the runner saved, never from the conversation.

use std::path::Path;

use serde_json::{Value, json};
use tools::ToolResult;

use super::{Shared, evaluation_dir, evaluation_state, read_json};
use crate::output::{self, Manifest, PinnedDir};
use crate::replay_evidence::{self, Loaded, Part};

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
    let dir = evaluation_dir(root, dir)?;
    let manifest: Manifest = read_json(&dir.join(output::MANIFEST_FILE))
        .map_err(|error| format!("not an evaluation directory: {error}"))?;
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
    let loaded = PinnedDir::open_root(&dir)
        .and_then(|root| root.open_dir("runs"))
        .and_then(|runs| runs.open_dir(&name))
        .map(|run_dir| replay_evidence::load(&run_dir));
    let mut value = match loaded {
        Ok(Loaded::Present(evidence)) => replay_evidence::answer(&evidence, part)?,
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

fn unavailable(state: &str, evidence: Value, note: &str) -> Value {
    json!({"state": state, "evidence": evidence, "note": note})
}
