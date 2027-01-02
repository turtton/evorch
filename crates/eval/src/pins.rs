//! The inputs an evaluation is started on and then run on, pinned by hash
//! (ADR 0036 §5, §9). A later change to any of them is detected, not followed:
//! the evaluation is refused, so what was pinned at the start is what runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::Config;
use runtime::tool_descriptions::BuiltinCatalog;
use serde::{Deserialize, Serialize};
use storage::eval_sample::sha256_hex;

use crate::report;
use crate::roles::{self, ModelRef};
use crate::runner;
use crate::source::OriginalThread;
use crate::workspace::{self, CommitIdentity};

pub mod judge;

/// An overlay as given: its text, and the parsed table.
#[derive(Debug, Clone)]
pub struct Overlay {
    pub text: String,
    /// The configuration the overlay sets.
    pub value: toml::Value,
    /// What its `[eval_candidate]` table asks for, resolved once where the
    /// overlay was read; never set for a common overlay.
    pub eval_candidate: Option<Arc<config::EvalCandidate>>,
}

/// The overlays each side loads: the baseline gets the common overlay, the
/// candidate gets the common overlay with the candidate's own over it. There
/// is no candidate side without a candidate overlay.
pub fn compose(
    common: Option<&Overlay>,
    candidate: Option<&Overlay>,
) -> (Option<toml::Value>, Option<toml::Value>) {
    let baseline = common.map(|overlay| overlay.value.clone());
    let candidate = candidate.map(|overlay| match common {
        Some(common) => merge(common.value.clone(), overlay.value.clone()),
        None => overlay.value.clone(),
    });
    (baseline, candidate)
}

/// Tables merge key by key, anything else is replaced: the semantics of the
/// configuration layers.
fn merge(base: toml::Value, over: toml::Value) -> toml::Value {
    match (base, over) {
        (toml::Value::Table(mut base), toml::Value::Table(over)) => {
            for (key, value) in over {
                let merged = match base.remove(&key) {
                    Some(existing) => merge(existing, value),
                    None => value,
                };
                base.insert(key, merged);
            }
            toml::Value::Table(base)
        }
        (_, over) => over,
    }
}

/// Hashes of everything an evaluation's result depends on that can change
/// between the start and the end of the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs {
    /// The sample's [`storage::eval_sample::EvalSample::content_hash`]; its
    /// checks and their version are part of it.
    pub sample_hash: Option<String>,
    pub common_hash: Option<String>,
    pub candidate_hash: Option<String>,
    /// The effective configuration, project layer included, each side runs on.
    pub baseline_config_hash: String,
    pub candidate_config_hash: Option<String>,
    /// The prompt and preset texts each side's configuration resolves to.
    pub baseline_prompts_hash: String,
    pub candidate_prompts_hash: Option<String>,
}

impl Inputs {
    /// One hash of all of them: what a start is bound to.
    pub fn digest(&self) -> String {
        sha256_hex(serde_json::to_string(self).unwrap_or_default().as_bytes())
    }

    /// The names of the inputs that differ from `other`.
    pub fn differences(&self, other: &Self) -> Vec<&'static str> {
        let mut names = Vec::new();
        let mut note = |name: &'static str, same: bool| {
            if !same {
                names.push(name);
            }
        };
        note("sample", self.sample_hash == other.sample_hash);
        note("common overlay", self.common_hash == other.common_hash);
        note(
            "candidate overlay",
            self.candidate_hash == other.candidate_hash,
        );
        note(
            "baseline configuration",
            self.baseline_config_hash == other.baseline_config_hash,
        );
        note(
            "candidate configuration",
            self.candidate_config_hash == other.candidate_config_hash,
        );
        note(
            "baseline prompt presets",
            self.baseline_prompts_hash == other.baseline_prompts_hash,
        );
        note(
            "candidate prompt presets",
            self.candidate_prompts_hash == other.candidate_prompts_hash,
        );
        names
    }
}

/// Hash the inputs as they are now, for a thread of `project_root`.
///
/// # Errors
/// A configuration or a preset cannot be resolved.
pub fn collect(
    user_config_dir: Option<&Path>,
    project_root: &Path,
    sample_hash: Option<String>,
    common: Option<&Overlay>,
    candidate: Option<&Overlay>,
) -> Result<Inputs, String> {
    let (baseline_overlay, candidate_overlay) = compose(common, candidate);
    let eval_candidate = candidate.and_then(|overlay| overlay.eval_candidate.as_ref());
    let baseline = runner::load_config(
        user_config_dir,
        Some(project_root),
        baseline_overlay.as_ref(),
    )
    .map_err(|error| error.to_string())?;
    let candidate_config = candidate_overlay
        .as_ref()
        .map(|overlay| {
            runner::load_candidate_config(
                user_config_dir,
                Some(project_root),
                Some(overlay),
                eval_candidate,
            )
            .map_err(|error| error.to_string())
        })
        .transpose()?;
    collect_from(
        user_config_dir,
        sample_hash,
        common,
        candidate,
        &baseline,
        candidate_config.as_ref(),
    )
}

/// [`collect`] over configurations already loaded, so that what is hashed is
/// exactly what a caller checks and runs.
///
/// # Errors
/// A preset cannot be resolved.
pub fn collect_from(
    user_config_dir: Option<&Path>,
    sample_hash: Option<String>,
    common: Option<&Overlay>,
    candidate: Option<&Overlay>,
    baseline: &Config,
    candidate_config: Option<&Config>,
) -> Result<Inputs, String> {
    let config_hash = |config: &Config| {
        serde_json::to_value(config)
            .map(|value| sha256_hex(value.to_string().as_bytes()))
            .map_err(|error| error.to_string())
    };
    Ok(Inputs {
        sample_hash,
        common_hash: common.map(|overlay| sha256_hex(overlay.text.as_bytes())),
        candidate_hash: candidate.map(|overlay| sha256_hex(overlay.text.as_bytes())),
        baseline_config_hash: config_hash(baseline)?,
        candidate_config_hash: candidate_config.map(config_hash).transpose()?,
        baseline_prompts_hash: prompts_hash(baseline, user_config_dir)?,
        candidate_prompts_hash: candidate_config
            .map(|config| prompts_hash(config, user_config_dir))
            .transpose()?,
    })
}

/// A hash of the prompt and preset texts `config` resolves to now.
///
/// # Errors
/// A preset cannot be resolved.
pub fn prompts_hash(config: &Config, user_config_dir: Option<&Path>) -> Result<String, String> {
    let sources = config::resolve_prompt_sources(config, user_config_dir)
        .map_err(|error| error.to_string())?;
    Ok(sources_hash(&sources))
}

/// [`prompts_hash`] of sources already resolved.
pub(crate) fn sources_hash(sources: &config::AgentPromptSources) -> String {
    sha256_hex(format!("{sources:?}").as_bytes())
}

/// What an evaluation that `eval_start` checked runs on, held in the core's
/// memory from the start to the job that runs it.
#[derive(Debug, Clone)]
pub struct PinnedRun {
    /// The thread the evaluation replays.
    pub thread_id: String,
    pub inputs: Inputs,
    /// The user's own configuration: the simulator, the budget and the judge.
    pub user: Config,
    pub baseline: Config,
    pub candidate: Option<Config>,
    /// The bytes of the [`judge::JudgeSnapshotV1`] later reports are made with.
    pub judge_bytes: Vec<u8>,
    /// The approval the job carries.
    pub digest: String,
}

impl PinnedRun {
    /// Pin the configurations of one evaluation. The digest covers both sides
    /// (through `inputs`), the judge settings and the simulator's binding.
    ///
    /// # Errors
    /// The judge settings or the simulator's binding cannot be serialized, or
    /// the judge settings are too large to keep.
    pub fn new(
        thread_id: String,
        inputs: Inputs,
        user: Config,
        baseline: Config,
        candidate: Option<Config>,
    ) -> Result<Self, String> {
        let judge_bytes =
            judge::JudgeSnapshotV1::project(&report::judge_config(&user)).to_bytes()?;
        let simulator = serde_json::to_vec(&runner::simulator_config(&user).1)
            .map_err(|error| error.to_string())?;
        let digest = sha256_hex(
            format!(
                "evorch-eval-pinned-v1\n{}\n{}\n{}",
                inputs.digest(),
                sha256_hex(&judge_bytes),
                sha256_hex(&simulator)
            )
            .as_bytes(),
        );
        Ok(Self {
            thread_id,
            inputs,
            user,
            baseline,
            candidate,
            judge_bytes,
            digest,
        })
    }
}

/// What this build is: the evaluation code's version, a hash of the tool
/// descriptions it ships (what a description change is measured against), and
/// a hash of the executable that runs the evaluation, which is what actually
/// identifies the build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Build {
    pub package: String,
    pub version: String,
    pub tool_descriptions_hash: String,
    /// File name of the running executable; `None` when it cannot be resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// SHA-256 of the running executable's bytes; `None` when it cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_sha256: Option<String>,
}

fn running_executable() -> &'static (Option<String>, Option<String>) {
    static EXECUTABLE: std::sync::OnceLock<(Option<String>, Option<String>)> =
        std::sync::OnceLock::new();
    EXECUTABLE.get_or_init(|| {
        let Ok(path) = std::env::current_exe() else {
            return (None, None);
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        (name, storage::eval_sample::sha256_file_hex(&path).ok())
    })
}

impl Build {
    pub fn current(catalog: &BuiltinCatalog) -> Self {
        let descriptions = serde_json::to_string(&catalog.descriptions()).unwrap_or_default();
        let (executable, executable_sha256) = running_executable().clone();
        Self {
            package: env!("CARGO_PKG_NAME").into(),
            version: env!("CARGO_PKG_VERSION").into(),
            tool_descriptions_hash: sha256_hex(descriptions.as_bytes()),
            executable,
            executable_sha256,
        }
    }
}

/// The project configuration a replay will load: that of the workspace
/// rebuilt from the thread's recorded start, not of the live checkout, which
/// may have moved on. Approval, change detection, pinning and the replays all
/// resolve the project layer here. The directory is removed when this drops.
pub struct Probe {
    root: PathBuf,
    /// The project root inside the rebuilt workspace.
    pub project_dir: PathBuf,
}

impl Probe {
    /// # Errors
    /// The workspace cannot be rebuilt from the recorded start.
    pub fn prepare(thread: &OriginalThread) -> Result<Self, String> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
        let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let root = std::env::temp_dir().join(format!("evorch-eval-probe-{suffix}"));
        let probe = |root: PathBuf| {
            workspace::prepare(
                &thread.source_toplevel,
                &thread.snapshot,
                &root.join("workspace"),
                &CommitIdentity::from_host(&thread.source_toplevel),
            )
            .map(|workspace| Self {
                project_dir: workspace.project_dir,
                root,
            })
        };
        probe(root.clone()).map_err(|error| {
            let _ = std::fs::remove_dir_all(&root);
            format!(
                "thread {}'s start cannot be rebuilt to read its project configuration: {error}",
                thread.thread_id
            )
        })
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// What the manifest records of the pinned inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pins {
    pub inputs: Inputs,
    /// [`Inputs::digest`]: the value a start carries.
    pub digest: String,
    pub build: Build,
    /// The models each side's starting role resolves to in its configuration;
    /// what the replays actually used is recorded per run.
    pub configured_models: BTreeMap<String, Vec<ModelRef>>,
    /// SHA-256 of the [`judge::FILE`] the evaluation kept for its reports;
    /// `None` when it kept none, and reports use the current configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_snapshot: Option<String>,
}

impl Pins {
    pub fn new(
        inputs: Inputs,
        build: Build,
        thread_role: &str,
        baseline: &Config,
        candidate: Option<&Config>,
    ) -> Self {
        let address = roles::address(thread_role);
        let models = |config: &Config| {
            address.map_or_else(Vec::new, |address| roles::role_models(config, address))
        };
        let mut configured_models =
            BTreeMap::from([(runner::BASELINE.to_owned(), models(baseline))]);
        if let Some(candidate) = candidate {
            configured_models.insert(runner::CANDIDATE.to_owned(), models(candidate));
        }
        Self {
            digest: inputs.digest(),
            inputs,
            build,
            configured_models,
            judge_snapshot: None,
        }
    }
}

/// Re-checks the pinned inputs before each replay.
pub struct Guard {
    pub user_config_dir: Option<PathBuf>,
    pub pinned: Inputs,
    pub check: Check,
    /// Keeps the rebuilt project on disk while the replays re-check it.
    pub probe: Option<std::sync::Arc<Probe>>,
}

/// What a [`Guard`] can find changed.
pub enum Check {
    /// The run loaded its configuration itself: everything is loaded again.
    Reload {
        project_root: PathBuf,
        common: Option<Overlay>,
        candidate: Option<Overlay>,
    },
    /// The run holds the configuration it runs on; only the preset texts it
    /// resolves are read while it runs.
    Presets {
        baseline: Box<Config>,
        candidate: Option<Box<Config>>,
    },
}

impl Guard {
    /// # Errors
    /// An input differs from the pinned one, or cannot be read.
    pub fn verify(&self) -> Result<(), String> {
        let user = self.user_config_dir.as_deref();
        let now = match &self.check {
            Check::Reload {
                project_root,
                common,
                candidate,
            } => collect(
                user,
                project_root,
                self.pinned.sample_hash.clone(),
                common.as_ref(),
                candidate.as_ref(),
            )?,
            Check::Presets {
                baseline,
                candidate,
            } => Inputs {
                baseline_prompts_hash: prompts_hash(baseline, user)?,
                candidate_prompts_hash: candidate
                    .as_ref()
                    .map(|config| prompts_hash(config, user))
                    .transpose()?,
                ..self.pinned.clone()
            },
        };
        match self.pinned.differences(&now).as_slice() {
            [] => Ok(()),
            changed => Err(format!(
                "{} changed after the evaluation started; nothing further was run, because the \
                 replays would no longer compare what was pinned",
                changed.join(", ")
            )),
        }
    }
}

#[cfg(test)]
mod tests;
