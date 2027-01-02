//! What the two tests of the `eval_report` / `eval_save_sample` catalog change share: the
//! definitions of the build before it (written out, never derived from the current ones), an
//! evaluation directory with a report that spans several pages, and the Evaluator's tools of
//! either build. Included by `cache_preservation_e2e` and `claude_agent_sdk_restart`.
#![allow(dead_code)]

use std::sync::Arc;

use eval::driver::{FinalOutput, FinalSource, Status};
use eval::evaluator::{EvaluatorContext, EvaluatorHost};
use eval::output::{BindingSummary, Manifest, RunEntry, StartSummary};
use eval::replay_evidence::ReplayEvidence;
use providers::ToolSpec;
use serde_json::{Value, json};
use tools::{Permissions, Tool, ToolError, ToolExecutionMode, ToolResult};

pub const REPORT: &str = "eval_report";
pub const SAVE: &str = "eval_save_sample";
pub const EVALUATION: &str = "20261020-000000-thread-1";

/// `eval_report`'s description before `run` existed, written out rather than derived.
pub const PREDECESSOR_REPORT: &str = "Without arguments, list recent evaluations with their state and progress, and the groups eval_start launched. With group, show each of that group's evaluations with its state, progress or one-line result, and a per-thread table. With dir, summarize that evaluation's report: per-aspect results with the judge's reasons, run statuses and metrics, costs, warnings and the process analysis. Only directories under the evaluation directory can be read. It reads progress or a result; it is not how to wait: call wait with no arguments for a group you started, and do not call this repeatedly to detect completion.";

/// `eval_report`'s input before `run`, `report_offset` and `shell_offset`.
pub fn predecessor_report_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": {"type": "string", "minLength": 1, "description": "An evaluation directory name as listed, or its path."},
            "group": {"type": "string", "minLength": 1, "description": "A group id from eval_start or the listing."},
        },
        "additionalProperties": false,
    })
}

/// `eval_save_sample`'s `checks` before `successful_shell_commands`.
pub fn predecessor_checks_schema() -> Value {
    let scope = json!({
        "description": "The runs the check looks at.",
        "oneOf": [
            {"const": "tree"},
            {
                "type": "object",
                "properties": {"roles": {"type": "array", "items": {"type": "string", "minLength": 1}, "minItems": 1}},
                "required": ["roles"],
                "additionalProperties": false,
            },
        ],
    });
    let calls = json!({"enum": ["direct", "including_children"]});
    json!({
        "type": "array",
        "maxItems": 32,
        "description": "Typed conditions on the recorded thread; there is no expression language. Every check names scope ({\"roles\": [..]} or \"tree\") and tool checks name calls (\"direct\" or \"including_children\", the latter also counting calls made inside run_js).",
        "items": {"oneOf": [
            {
                "type": "object",
                "description": "A tool succeeded at least min and/or at most max times.",
                "properties": {
                    "type": {"const": "successful_calls"},
                    "tool": {"type": "string", "minLength": 1},
                    "min": {"type": "integer", "minimum": 1},
                    "max": {"type": "integer", "minimum": 0},
                    "scope": scope,
                    "calls": calls,
                },
                "required": ["type", "tool", "scope", "calls"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "description": "A tool ended in an error at most max times.",
                "properties": {
                    "type": {"const": "tool_errors"},
                    "tool": {"type": "string", "minLength": 1},
                    "max": {"type": "integer", "minimum": 0},
                    "scope": scope,
                    "calls": calls,
                },
                "required": ["type", "tool", "max", "scope", "calls"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "description": "A diagnostic code was raised at most max times.",
                "properties": {
                    "type": {"const": "diagnostics"},
                    "code": {"type": "string", "minLength": 1},
                    "max": {"type": "integer", "minimum": 0},
                    "scope": scope,
                },
                "required": ["type", "code", "max", "scope"],
                "additionalProperties": false,
            },
        ]},
    })
}

/// The catalog of the build before this change: the successor's with those two definitions of
/// that build, nothing else.
pub fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut old = successor.to_vec();
    if let Some(report) = old.iter_mut().find(|tool| tool.name == REPORT) {
        report.description = PREDECESSOR_REPORT.into();
        report.description_overridden = false;
        report.input_schema = predecessor_report_schema();
    }
    if let Some(save) = old.iter_mut().find(|tool| tool.name == SAVE) {
        save.input_schema["properties"]["checks"] = predecessor_checks_schema();
    }
    old
}

pub struct NoHost;
impl EvaluatorHost for NoHost {
    fn deliver_notice(&self, _: &str, _: &str) -> Result<String, String> {
        Err("no run receives notices in this test".into())
    }
    fn reload_config(&self) -> Result<(), String> {
        Ok(())
    }
}

/// A finished evaluation with one replay whose stored final report spans several pages.
pub fn evaluation(user: &std::path::Path) {
    let dir = user.join("eval").join(EVALUATION);
    let run_dir = dir.join("runs").join("candidate-1");
    std::fs::create_dir_all(&run_dir).unwrap();
    let entry = RunEntry {
        label: "candidate".into(),
        index: 1,
        dir: "runs/candidate-1".into(),
        nonce: "nonce".into(),
        observed: None,
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: Some("2026-10-20T00:10:00.000Z".into()),
        status: None,
    };
    let manifest = Manifest {
        thread_id: "thread-1".into(),
        source_db: "/nowhere/evorch-events.db".into(),
        start: StartSummary {
            project_root: "/project".into(),
            repository: "/project".into(),
            repo_prefix: String::new(),
            head_commit: "abc".into(),
            head_ref: None,
            diff_bytes: 0,
            untracked_entries: 0,
            captured_at_ns: 1,
        },
        original_turns: Vec::new(),
        problem: None,
        sample: None,
        verify: None,
        candidate_overlay: Some(String::new()),
        swapped_roles: Vec::new(),
        common_overlay: None,
        changes: Default::default(),
        pins: None,
        configurations: vec!["baseline".into(), "candidate".into()],
        repeat: 1,
        simulator: BindingSummary {
            source: "agents.worker".into(),
            binding: Default::default(),
        },
        budget: Default::default(),
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: Some("2026-10-20T00:20:00.000Z".into()),
        runs: vec![entry],
    };
    eval::output::write_json(&dir.join(eval::output::MANIFEST_FILE), &manifest).unwrap();
    ReplayEvidence::build(
        "candidate",
        1,
        Status::Completed,
        &FinalOutput::Available {
            source: FinalSource::CompletedTurn,
            text: report_text(),
        },
        Some(&[]),
    )
    .write(&run_dir)
    .unwrap();
}
/// The report `evaluation` stores: several 4096-byte pages of lines the pages can be told apart by.
pub fn report_text() -> String {
    (0..600)
        .map(|line| format!("final report line {line:04}\n"))
        .collect()
}

/// A tool of this build's Evaluator catalog with the words the build before this change gave it:
/// it runs the current code, so what it offers is only the old definition.
pub struct OldWords {
    inner: Arc<dyn Tool>,
    description: String,
    schema: Value,
}

impl OldWords {
    /// `inner` offered with another build's words.
    pub fn new(inner: Arc<dyn Tool>, description: String, schema: Value) -> Self {
        Self {
            inner,
            description,
            schema,
        }
    }
}

#[async_trait::async_trait]
impl Tool for OldWords {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn fixed_host_description(&self) -> bool {
        self.inner.fixed_host_description()
    }
    fn schema(&self) -> Value {
        self.schema.clone()
    }
    fn permissions(&self) -> Permissions {
        self.inner.permissions()
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        self.inner.execution_mode()
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        self.inner.execute(args).await
    }
}

/// The Evaluator's tools of this build over `user`'s evaluations.
pub fn evaluator_tools(
    database: std::path::PathBuf,
    storage: &storage::Storage,
    user: &std::path::Path,
    bus: &Arc<event_bus::EventBus>,
) -> Vec<Arc<dyn Tool>> {
    eval::evaluator::tools(EvaluatorContext {
        database,
        storage: storage.handle(),
        user_config_dir: user.to_path_buf(),
        catalog_dir: None,
        bus: bus.clone(),
        host: Arc::new(NoHost),
        cli: None,
    })
}

/// `tools` as the build before this change offered them: `eval_report` and `eval_save_sample`
/// with their old definitions, every other tool as it is.
pub fn predecessor_tools(tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| match tool.name() {
            REPORT => Arc::new(OldWords {
                description: PREDECESSOR_REPORT.to_owned(),
                schema: predecessor_report_schema(),
                inner: tool,
            }) as Arc<dyn Tool>,
            SAVE => {
                let mut schema = tool.schema();
                schema["properties"]["checks"] = predecessor_checks_schema();
                Arc::new(OldWords {
                    description: tool.description().to_owned(),
                    schema,
                    inner: tool,
                })
            }
            _ => tool,
        })
        .collect()
}
