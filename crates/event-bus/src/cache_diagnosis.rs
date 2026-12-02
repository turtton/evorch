//! Typed prompt-cache miss diagnosis. Observation only: these values name which
//! part of a request's input changed and which known boundary (if any) explains
//! it. They never carry prompt text, tool arguments or the cache affinity key.
use serde::{Deserialize, Serialize};

/// A part of the provider input compared between two consecutive Agent requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheInputComponent {
    /// Instructions / system / developer input.
    System,
    /// Tool definitions, including Responses Lite `additional_tools`.
    Tools,
    /// Conversation messages (everything that is neither System nor Tools).
    History,
    /// Model identifier and every other request setting.
    ModelSettings,
    /// The `prompt_cache_key` the request carried.
    AffinityKey,
}

/// A known, intended boundary that restarts the prompt cache. Only these four exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheBoundary {
    /// A committed context replacement (manual, automatic, tool or official compaction).
    Compaction,
    /// The first request to a different role-chain member.
    RoleChain,
    /// A planned core handoff to a build with different effective tool schemas.
    HandoffTools,
    /// A process restart that restored a run under a different effective tool catalog.
    RestartTools,
}

/// Why two requests cannot be compared. A fixed vocabulary; never GUI-visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheIncomparableReason {
    /// No earlier Agent request is known (first request, new run, fork).
    NoPreviousRequest,
    /// A saved observation was missing, of another version, corrupt or not this run's.
    RestoredStateUnusable,
    /// The request's wire shape cannot be split into components.
    UnsupportedWireShape,
    /// The previous request used another wire protocol.
    ProtocolChanged,
    /// The user's model / effort / speed selection was applied.
    UserSelectionChanged,
    /// The Responses account or scope changed.
    ResponsesScopeChanged,
    /// A model switch was prepared without the run moving to another role-chain member.
    ModelSwitchWithoutMemberChange,
}

/// Result of comparing one Agent request's input with the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheInputOutcome {
    /// No component changed beyond an ordinary append.
    Stable,
    /// Every changed component is explained by a recorded boundary.
    Expected,
    /// At least one changed component has no explaining boundary.
    Unexpected,
    /// The comparison is not possible; nothing is claimed.
    Incomparable,
}

/// Input-side diagnosis of one Agent request, made when it is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheInputDiagnosis {
    /// The request this one was compared with (last *started* Agent attempt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_request_id: Option<String>,
    pub outcome: CacheInputOutcome,
    /// Components that changed (empty when none changed or when not comparable).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<CacheInputComponent>,
    /// Boundaries that explained at least one changed component, or were the evidence
    /// recorded for an incomparable request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boundaries: Vec<CacheBoundary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomparable: Vec<CacheIncomparableReason>,
    /// Changed components no boundary explains (non-empty exactly when `Unexpected`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexplained: Vec<CacheInputComponent>,
}

/// Final diagnosis attached to a completed request: the input diagnosis made at send
/// time plus what the measured retention said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMissDiagnosis {
    pub input: CacheInputDiagnosis,
    /// A valid warm baseline existed and the retention ratio fell under the threshold.
    pub retention_drop: bool,
    /// The retention comparison window (not the provider's TTL) had expired.
    pub window_expired: bool,
}

/// Why the GUI is told about a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMissReason {
    /// A changed input component no known boundary explains.
    UnexplainedInputChange,
    /// The input did not change but the measured reuse dropped.
    ReuseDropWithoutInputChange,
}

/// The only thing a client is told: a reason and the unexplained components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMissNotice {
    pub reason: CacheMissReason,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<CacheInputComponent>,
}

impl CacheInputDiagnosis {
    /// The notice an unexpected input change deserves, if any.
    #[must_use]
    pub fn notice(&self) -> Option<CacheMissNotice> {
        (self.outcome == CacheInputOutcome::Unexpected).then(|| CacheMissNotice {
            reason: CacheMissReason::UnexplainedInputChange,
            components: self.unexplained.clone(),
        })
    }
}

impl CacheMissDiagnosis {
    /// The notice for a completed request: an unexplained input change, or a measured drop
    /// in reuse although the input was stable. Everything else is silent.
    #[must_use]
    pub fn notice(&self) -> Option<CacheMissNotice> {
        self.input.notice().or_else(|| {
            (self.retention_drop && self.input.outcome == CacheInputOutcome::Stable).then(|| {
                CacheMissNotice {
                    reason: CacheMissReason::ReuseDropWithoutInputChange,
                    components: Vec::new(),
                }
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(outcome: CacheInputOutcome) -> CacheInputDiagnosis {
        CacheInputDiagnosis {
            previous_request_id: Some("req-1".into()),
            outcome,
            changed: vec![CacheInputComponent::Tools],
            boundaries: vec![CacheBoundary::Compaction],
            incomparable: Vec::new(),
            unexplained: vec![CacheInputComponent::Tools],
        }
    }

    #[test]
    fn only_an_unexplained_change_or_a_reuse_drop_over_a_stable_input_is_a_notice() {
        for outcome in [
            CacheInputOutcome::Stable,
            CacheInputOutcome::Expected,
            CacheInputOutcome::Incomparable,
        ] {
            assert_eq!(input(outcome).notice(), None);
            let silent = CacheMissDiagnosis {
                input: input(outcome),
                retention_drop: outcome != CacheInputOutcome::Stable,
                window_expired: false,
            };
            assert_eq!(silent.notice(), None, "{outcome:?}");
        }
        let unexpected = input(CacheInputOutcome::Unexpected).notice().unwrap();
        assert_eq!(unexpected.reason, CacheMissReason::UnexplainedInputChange);
        assert_eq!(unexpected.components, [CacheInputComponent::Tools]);
        let stable_drop = CacheMissDiagnosis {
            input: input(CacheInputOutcome::Stable),
            retention_drop: true,
            window_expired: false,
        };
        assert_eq!(
            stable_drop.notice().unwrap().reason,
            CacheMissReason::ReuseDropWithoutInputChange
        );
    }

    #[test]
    fn an_expired_comparison_window_alone_is_silent() {
        let expired = CacheMissDiagnosis {
            input: input(CacheInputOutcome::Stable),
            retention_drop: false,
            window_expired: true,
        };
        assert_eq!(expired.notice(), None);
    }

    #[test]
    fn the_diagnosis_round_trips_and_carries_only_fixed_vocabulary() {
        let diagnosis = CacheMissDiagnosis {
            input: input(CacheInputOutcome::Unexpected),
            retention_drop: false,
            window_expired: false,
        };
        let text = serde_json::to_string(&diagnosis).unwrap();
        assert_eq!(
            serde_json::from_str::<CacheMissDiagnosis>(&text).unwrap(),
            diagnosis
        );
        assert!(text.contains("\"unexpected\"") && text.contains("\"tools\""));
    }
}
