//! Inputs to the host issue submission service. This crate grants no authority
//! and does not know about scopes, configuration, or how issues are sent.

pub mod registry;

use std::{fmt, num::NonZeroU64};

use serde::{Deserialize, Serialize};

pub use registry::ReportTopic;

pub const MAX_SOURCE_BYTES: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct LocalSourceText(String);

impl LocalSourceText {
    pub fn new(text: String) -> Result<Self, InvalidInput> {
        if text.len() > MAX_SOURCE_BYTES {
            return Err(InvalidInput);
        }
        Ok(Self(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LocalSourceText {
    type Error = InvalidInput;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl fmt::Debug for LocalSourceText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalSourceText([private])")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidInput;

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid issue report input")
    }
}

impl std::error::Error for InvalidInput {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressDetector {
    BudgetTracker,
    EscalationDetector,
    Other,
}

impl ProgressDetector {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BudgetTracker => "budget_tracker",
            Self::EscalationDetector => "escalation_detector",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TopicFacts {
    None {},
    NoProgress {
        detector: ProgressDetector,
        count: Option<u32>,
    },
    LaneUncollectedCreationSuppressed {
        uncollected_lane_open_count: Option<u32>,
        threshold: Option<u32>,
    },
    ObserverLagged {
        skipped_events: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicFacts {
    pub severity: Severity,
    pub occurrences: NonZeroU64,
    pub topic_facts: TopicFacts,
}

/// Only constructed with a registered topic and its permitted facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UncheckedDraftInput")]
pub struct IssueDraftInput {
    topic: ReportTopic,
    facts: PublicFacts,
    excerpt: Option<LocalSourceText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedDraftInput {
    topic: ReportTopic,
    facts: PublicFacts,
    excerpt: Option<LocalSourceText>,
}

impl TryFrom<UncheckedDraftInput> for IssueDraftInput {
    type Error = InvalidInput;

    fn try_from(value: UncheckedDraftInput) -> Result<Self, Self::Error> {
        Self::new(value.topic, value.facts, value.excerpt)
    }
}

impl IssueDraftInput {
    pub fn new(
        topic: ReportTopic,
        facts: PublicFacts,
        excerpt: Option<LocalSourceText>,
    ) -> Result<Self, InvalidInput> {
        if !topic.accepts(facts.topic_facts)
            || excerpt.as_ref().is_some_and(|text| {
                topic.registration().excerpt.is_none() || text.0.len() > MAX_SOURCE_BYTES
            })
        {
            return Err(InvalidInput);
        }
        Ok(Self {
            topic,
            facts,
            excerpt,
        })
    }

    pub fn topic(&self) -> ReportTopic {
        self.topic
    }

    pub fn facts(&self) -> PublicFacts {
        self.facts
    }

    pub fn excerpt(&self) -> Option<&LocalSourceText> {
        self.excerpt.as_ref()
    }

    /// Stable identity independent of occurrences, scope and public description.
    pub fn problem_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(b"evorch-issue-problem\0");
        hash.update(self.topic.registration().id.as_bytes());
        hash.update(b"\0");
        hash.update(self.topic.classifier(self.facts.topic_facts).as_bytes());
        format!("{:x}", hash.finalize())
    }
}

#[cfg(test)]
mod tests;
