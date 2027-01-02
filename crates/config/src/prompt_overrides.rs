//! Replacement bodies for the prompts of existing roles and categories.
//!
//! This is the definition only: how an evaluation candidate carries it is in
//! [`crate::eval_candidate`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::agent_categories::CategoryId;
use crate::presets::MAX_PRESET_BYTES;
use crate::{AgentPromptSources, ConfigError};

/// The config keys of the roles whose baseline prompt can be replaced.
pub const PROMPT_ROLE_KEYS: [&str; 9] = [
    "orchestrator",
    "explorer",
    "worker",
    "reviewer",
    "web_researcher",
    "planner",
    "advisor",
    "multimodal_looker",
    "evaluator",
];

/// The key a role's baseline has in [`AgentPromptSources::role_baselines`]: the
/// role's name, which has no separator.
#[must_use]
pub fn role_baseline_key(role: &str) -> String {
    role.replace('_', "")
}

/// Where a replacement body was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptSource {
    /// Written in the configuration itself.
    Inline,
    /// A file, named relative to the directory it may be read from.
    File { relative: PathBuf },
}

/// One replacement body and its hash.
#[derive(Clone, PartialEq, Eq)]
pub struct PromptBody {
    pub text: String,
    /// SHA-256 of `text`, as lowercase hex.
    pub sha256: String,
    pub source: PromptSource,
}

impl PromptBody {
    #[must_use]
    pub fn new(text: String, source: PromptSource) -> Self {
        let sha256 = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            text,
            sha256,
            source,
        }
    }
}

// The body is left out, so that a configuration printed for diagnostics does not carry it.
impl fmt::Debug for PromptBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PromptBody")
            .field("sha256", &self.sha256)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Replacement bodies, by role config key and by registered category name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptOverrides {
    pub roles: BTreeMap<String, PromptBody>,
    pub categories: BTreeMap<String, PromptBody>,
}

impl PromptOverrides {
    /// # Errors
    /// A key names no existing role or registered category, or a body is larger
    /// than a preset file may be.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |path: String, message: String| ConfigError::InvalidField { path, message };
        for (role, body) in &self.roles {
            let path = format!("eval_candidate.roles.{role}");
            if !PROMPT_ROLE_KEYS.contains(&role.as_str()) {
                return Err(invalid(path, "unknown role".into()));
            }
            check_size(body).map_err(|message| invalid(path, message))?;
        }
        for (category, body) in &self.categories {
            let path = format!("eval_candidate.categories.{category}");
            if CategoryId::parse(category).is_none() {
                return Err(invalid(path, "unknown category".into()));
            }
            check_size(body).map_err(|message| invalid(path, message))?;
        }
        Ok(())
    }

    /// Put the replacements over the resolved sources.
    pub(crate) fn apply(&self, sources: &mut AgentPromptSources) {
        for (role, body) in &self.roles {
            sources
                .role_baselines
                .insert(role_baseline_key(role), body.text.clone());
        }
        for (category, body) in &self.categories {
            sources
                .category_overlays
                .insert(category.clone(), body.text.clone());
        }
    }
}

fn check_size(body: &PromptBody) -> Result<(), String> {
    if body.text.len() as u64 > MAX_PRESET_BYTES {
        return Err(format!(
            "the prompt is too large: {} bytes (limit {MAX_PRESET_BYTES})",
            body.text.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
