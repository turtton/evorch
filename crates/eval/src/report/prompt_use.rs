//! Which runs of a candidate replay were sent a replaced prompt (ADR 0036).
//!
//! A replacement counts as used by a run only on evidence of both: a model
//! request of the run's agent that succeeded, and the role and category in the
//! run's saved context.

use std::collections::BTreeSet;

use event_bus::RequestPurpose;
use storage::RunContextRecord;

use crate::changes::{self, PromptChange};
use crate::metrics::RunRecord;
use crate::roles;

/// What one candidate replay shows of the replaced prompts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptUse {
    /// For each of `Changes.prompts`, in order, the runs that were sent it.
    Read(Vec<BTreeSet<String>>),
    /// The replay left no run database.
    Missing,
    /// Its saved run contexts could not be read.
    Unreadable(String),
}

impl PromptUse {
    /// The runs that were sent the prompt at `at` of `Changes.prompts`.
    pub fn runs(&self, at: usize) -> Option<&BTreeSet<String>> {
        match self {
            Self::Read(targets) => targets.get(at).filter(|runs| !runs.is_empty()),
            Self::Missing | Self::Unreadable(_) => None,
        }
    }

    /// Every run that was sent any replaced prompt.
    pub fn all_runs(&self) -> BTreeSet<String> {
        match self {
            Self::Read(targets) => targets.iter().flatten().cloned().collect(),
            Self::Missing | Self::Unreadable(_) => BTreeSet::new(),
        }
    }

    /// Why the prompt of `target` is not shown as used.
    pub fn unused_reason(&self, target: &str) -> String {
        match self {
            Self::Read(_) => {
                format!("no candidate run of `{target}` completed a model request")
            }
            Self::Missing => "the candidate replay left no record".into(),
            Self::Unreadable(_) => "the candidate replay's record could not be read".into(),
        }
    }
}

/// `contexts` reads the saved contexts of the given runs, once.
pub(super) fn observe<E: std::fmt::Display>(
    prompts: &[PromptChange],
    record: &RunRecord,
    contexts: impl FnOnce(&[String]) -> Result<Vec<RunContextRecord>, E>,
) -> PromptUse {
    let agent = RequestPurpose::Agent.as_str();
    let requested: BTreeSet<&String> = record
        .requests
        .iter()
        .filter(|request| request.purpose.as_deref() == Some(agent) && !request.failed)
        .filter_map(|request| request.run_id.as_ref())
        .collect();
    let requested: Vec<String> = requested.into_iter().cloned().collect();
    let contexts = match contexts(&requested) {
        Ok(contexts) => contexts,
        Err(error) => return PromptUse::Unreadable(error.to_string()),
    };
    let mut targets = vec![BTreeSet::new(); prompts.len()];
    for context in contexts {
        // A run whose settings cannot be read shows neither its role nor its category.
        let Ok(config) = serde_json::from_str::<serde_json::Value>(&context.config_json) else {
            continue;
        };
        let address = roles::address(&context.role);
        let category = config.get("category").and_then(serde_json::Value::as_str);
        for (prompt, runs) in prompts.iter().zip(&mut targets) {
            let Some((role, wanted)) = changes::prompt_target(&prompt.target) else {
                continue;
            };
            if address == Some(role)
                && wanted.is_none_or(|wanted| category == Some(wanted.as_str()))
            {
                runs.insert(context.run_id.clone());
            }
        }
    }
    PromptUse::Read(targets)
}

#[cfg(test)]
mod tests;
