use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use event_bus::{AgentRunPhase, Event, EventKind, UsageEvent};
use runtime::benchmark::{BenchmarkCheckpoint, BenchmarkRecorder};
use runtime::snapshot::{SnapshotId, SnapshotStore};
use serde::{Deserialize, Serialize};

#[cfg(windows)]
pub(super) use super::windows::{copy_fixture, file_inventory, reject_git_metadata};
use super::{BenchmarkResult, TaskSpec, invalid};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Metrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub elapsed_ms: u64,
    /// Prices vary by provider; token accounting does not imply measured cost.
    pub cost: Option<f64>,
}

impl Metrics {
    pub fn from_events(events: &[Event], elapsed_ms: u64) -> Self {
        let mut metrics = Self {
            elapsed_ms,
            ..Self::default()
        };
        for event in events {
            if let EventKind::Usage(UsageEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                ..
            }) = &event.kind
            {
                metrics.input_tokens = metrics.input_tokens.saturating_add(*input_tokens);
                metrics.output_tokens = metrics.output_tokens.saturating_add(*output_tokens);
                metrics.cache_read_tokens =
                    metrics.cache_read_tokens.saturating_add(*cache_read_tokens);
                metrics.cache_write_tokens = metrics
                    .cache_write_tokens
                    .saturating_add(*cache_write_tokens);
            }
        }
        metrics
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub passed: bool,
    pub output: String,
    pub verifier_tampered: Vec<PathBuf>,
    pub unexpected_changes: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trial {
    pub name: String,
    pub candidate: Option<runtime::ModelPreference>,
    pub phase: AgentRunPhase,
    pub final_text: Option<String>,
    pub error: Option<String>,
    pub diff: String,
    pub metrics: Metrics,
    pub evaluation: Evaluation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Baseline {
    pub version: u32,
    pub spec: TaskSpec,
    pub workspace: PathBuf,
    pub user_config_dir: Option<PathBuf>,
    pub initial_snapshot: String,
    pub checkpoint_snapshot: Option<String>,
    pub checkpoint: Option<BenchmarkCheckpoint>,
    pub local: Option<Trial>,
    pub full: Trial,
    pub protected: BTreeMap<PathBuf, Vec<u8>>,
    pub original_files: BTreeMap<PathBuf, Vec<u8>>,
    /// Terminal failure may leave process teardown unproven. Never reuse this
    /// workspace even if the companion poison marker is manually deleted.
    pub poisoned: Option<String>,
}

/// A report may contain many trials. All reads share one Windows budget.
pub(super) struct MetadataReader {
    #[cfg(windows)]
    remaining: u64,
}

impl MetadataReader {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            remaining: windows_security::appcontainer::SnapshotLimits::default().bytes,
        }
    }

    pub fn json<T: serde::de::DeserializeOwned>(&mut self, path: &Path) -> BenchmarkResult<T> {
        #[cfg(windows)]
        let bytes = super::windows::private::read(path, &mut self.remaining)?;
        #[cfg(not(windows))]
        let bytes = std::fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub(super) fn present(path: &Path) -> BenchmarkResult<bool> {
    #[cfg(windows)]
    return super::windows::private::present(path);
    #[cfg(not(windows))]
    Ok(path.try_exists()?)
}

pub(super) fn publish(path: &Path, bytes: &[u8]) -> BenchmarkResult<()> {
    #[cfg(windows)]
    return super::windows::private::publish(path, bytes);
    #[cfg(not(windows))]
    {
        use std::io::Write;
        let parent = path
            .parent()
            .ok_or_else(|| invalid("missing record parent"))?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(bytes)?;
        file.persist(path)?;
        Ok(())
    }
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> BenchmarkResult<()> {
    #[cfg(windows)]
    return super::windows::private::write_json(path, value);
    #[cfg(not(windows))]
    publish(path, &serde_json::to_vec_pretty(value)?)
}

/// Copy source files only. Symlinks and special files cannot acquire authority
/// over the original fixture or escape the benchmark workspace.
#[cfg(not(windows))]
pub(crate) fn copy_fixture(source: &Path, destination: &Path) -> BenchmarkResult<()> {
    std::fs::create_dir(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == "target" {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_fixture(&entry.path(), &destination.join(name))?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), destination.join(name))?;
        } else {
            return Err(invalid(format!(
                "fixture contains a symlink or special file: {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

/// Git's snapshot index omits repository metadata and treats embedded repos as
/// gitlinks. Reject newly created repositories instead of carrying future refs
/// into another frozen replay.
#[cfg(not(windows))]
pub(crate) fn reject_git_metadata(workspace: &Path) -> BenchmarkResult<()> {
    for entry in std::fs::read_dir(workspace)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            return Err(invalid(format!(
                "benchmark workspace must stay .git-free: {}; retain this failed workspace for inspection before removing the metadata",
                entry.path().display()
            )));
        }
        if entry.file_type()?.is_dir() {
            reject_git_metadata(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn file_inventory(workspace: &Path) -> BenchmarkResult<BTreeMap<PathBuf, Vec<u8>>> {
    fn walk(
        root: &Path,
        directory: &Path,
        files: &mut BTreeMap<PathBuf, Vec<u8>>,
    ) -> BenchmarkResult<()> {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(root)?.to_path_buf();
            if relative == Path::new("target") || relative == Path::new(".benchmark-tool-output") {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(root, &path, files)?;
            } else if kind.is_file() {
                files.insert(relative, std::fs::read(path)?);
            } else {
                return Err(invalid(format!(
                    "verification rejects symlink or special file: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(workspace, workspace, &mut files)?;
    Ok(files)
}

pub(crate) fn protected_files(
    spec: &TaskSpec,
    inventory: &BTreeMap<PathBuf, Vec<u8>>,
) -> BenchmarkResult<BTreeMap<PathBuf, Vec<u8>>> {
    spec.verifier
        .protected_paths
        .iter()
        .map(|path| {
            let bytes = inventory.get(path).ok_or_else(|| {
                invalid("protected verifier file is missing or outside workspace")
            })?;
            Ok((path.clone(), bytes.clone()))
        })
        .collect()
}

pub(crate) fn tampered_files(
    protected: &BTreeMap<PathBuf, Vec<u8>>,
    inventory: &BTreeMap<PathBuf, Vec<u8>>,
) -> Vec<PathBuf> {
    protected
        .iter()
        .filter(|(path, bytes)| inventory.get(*path) != Some(*bytes))
        .map(|(path, _)| path.clone())
        .collect()
}

pub(crate) struct CaptureState {
    pub store: SnapshotStore,
    pub checkpoint: Option<BenchmarkCheckpoint>,
    pub snapshot: Option<SnapshotId>,
    pub local: Option<(AgentRunPhase, Option<String>, Option<SnapshotId>)>,
}

pub(crate) struct Recorder {
    pub state: Mutex<CaptureState>,
    pub directory: PathBuf,
}

#[async_trait]
impl BenchmarkRecorder for Recorder {
    async fn capture(&self, checkpoint: &BenchmarkCheckpoint) -> Result<(), String> {
        reject_git_metadata(&checkpoint.workspace_root).map_err(|e| e.to_string())?;
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        let snapshot = state.store.capture_all().map_err(|e| e.to_string())?;
        write_json(&self.directory.join("checkpoint.json"), checkpoint)
            .map_err(|e| e.to_string())?;
        publish(
            &self.directory.join("checkpoint-snapshot.txt"),
            snapshot.as_str().as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        state.checkpoint = Some(checkpoint.clone());
        state.snapshot = Some(snapshot);
        Ok(())
    }

    async fn completed(
        &self,
        checkpoint: &BenchmarkCheckpoint,
        phase: AgentRunPhase,
        result: Option<&str>,
    ) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if phase != AgentRunPhase::Done {
            state.local = Some((phase, result.map(str::to_owned), None));
            write_json(&self.directory.join("poisoned.json"), &serde_json::json!({"reason":"selected delegation did not complete; teardown not proven"})).map_err(|e| e.to_string())?;
            return Ok(());
        }
        reject_git_metadata(&checkpoint.workspace_root).map_err(|e| e.to_string())?;
        let snapshot = state.store.capture_all().map_err(|e| e.to_string())?;
        state.local = Some((phase, result.map(str::to_owned), Some(snapshot)));
        Ok(())
    }
}
pub(crate) fn skipped_evaluation() -> Evaluation {
    Evaluation {
        passed: false,
        output:
            "verification skipped: execution did not complete and process teardown is not proven"
                .into(),
        verifier_tampered: vec![],
        unexpected_changes: vec![],
    }
}
