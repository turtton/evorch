//! Registration for publication. For each new topic register a producer, stable
//! id, code, fixed title, allowed provenance and optional excerpt field. Add
//! closed typed facts and an identity classifier only when the issue actually
//! needs to distinguish problems by that fact. Add a producer-specific host
//! adapter; confirmation, status and transport are not registered here.

use serde::{Deserialize, Serialize};

use crate::TopicFacts;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Producer {
    SelfImprovement,
}

impl Producer {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfImprovement => "self_improvement",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationSource {
    Diagnostic,
    RunError,
    SkillDiagnostic,
    Lesson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcerptField {
    Detail,
    CrashMessageOrDetail,
    Reason,
    Content,
}

#[derive(Debug, Clone, Copy)]
pub struct Registration {
    pub producer: Producer,
    pub id: &'static str,
    pub code: &'static str,
    pub title: &'static str,
    pub source: ObservationSource,
    pub excerpt: Option<ExcerptField>,
}

/// Closed subtypes with an explicit wire spelling (unrelated to enum order).
macro_rules! classes {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name { $(#[serde(rename = $value)] $variant),+ }
        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }
            pub fn parse(value: &str) -> Option<Self> {
                match value { $($value => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

classes!(RunErrorClass {
    StorageBusy => "storage_busy",
    Persist => "persist",
    ContextWindow => "context_window",
    Scratch => "scratch",
    Runtime => "runtime",
    Unclassified => "unclassified",
});
classes!(SkillDiagnosticKind {
    DiscoveryError => "DiscoveryError",
    ValidationError => "ValidationError",
    Shadowed => "Shadowed",
});

macro_rules! registry {
    ($($topic:ident : $id:literal, $title:literal, $excerpt:expr;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "code", from = "RawTopic")]
        pub enum ReportTopic {
            $($topic,)+
            RunError { class: RunErrorClass },
            SkillDiagnostic { kind: SkillDiagnosticKind },
            LessonPromoted,
        }

        #[derive(Deserialize)]
        #[serde(tag = "code", deny_unknown_fields)]
        enum RawTopic {
            $($topic {},)+
            RunError { class: RunErrorClass },
            SkillDiagnostic { kind: SkillDiagnosticKind },
            LessonPromoted {},
        }

        impl From<RawTopic> for ReportTopic {
            fn from(raw: RawTopic) -> Self {
                match raw {
                    $(RawTopic::$topic {} => Self::$topic,)+
                    RawTopic::RunError { class } => Self::RunError { class },
                    RawTopic::SkillDiagnostic { kind } => Self::SkillDiagnostic { kind },
                    RawTopic::LessonPromoted {} => Self::LessonPromoted,
                }
            }
        }

        impl ReportTopic {
            pub fn from_observation(source: ObservationSource, code: &str) -> Option<Self> {
                let topic = match code {
                    $(stringify!($topic) => Self::$topic,)+
                    "LessonPromoted" => Self::LessonPromoted,
                    _ => match code.split_once(':')? {
                        ("RunError", class) => Self::RunError { class: RunErrorClass::parse(class)? },
                        ("SkillDiagnostic", kind) => Self::SkillDiagnostic { kind: SkillDiagnosticKind::parse(kind)? },
                        _ => return None,
                    },
                };
                (topic.registration().source == source).then_some(topic)
            }

            pub const fn registration(self) -> Registration {
                match self {
                    $(Self::$topic => entry($id, stringify!($topic), $title, ObservationSource::Diagnostic, $excerpt),)+
                    Self::RunError { .. } => entry("run-error", "RunError", "Run failed: ", ObservationSource::RunError, Some(ExcerptField::Reason)),
                    Self::SkillDiagnostic { .. } => entry("skill-diagnostic", "SkillDiagnostic", "Skill diagnostic: ", ObservationSource::SkillDiagnostic, Some(ExcerptField::Detail)),
                    Self::LessonPromoted => entry("lesson-promoted", "LessonPromoted", "Harness improvement lesson detected", ObservationSource::Lesson, Some(ExcerptField::Content)),
                }
            }
        }
    };
}

use ExcerptField::{CrashMessageOrDetail, Detail};
registry! {
    NoProgress: "no-progress", "No progress detected in run", Some(Detail);
    IdenticalToolCalls: "identical-tool-calls", "Repeated identical tool calls detected", Some(Detail);
    DelegationRetracted: "delegation-retracted", "Delegation retracted immediately after launch", Some(Detail);
    LearningPipelineFailed: "learning-pipeline-failed", "Learning pipeline failed", Some(Detail);
    ContextSnapshotFailed: "context-snapshot-failed", "Context snapshot failed", Some(Detail);
    HostInputReceiptFailed: "host-input-receipt-failed", "Host input receipt failed", Some(Detail);
    EscalationHandoffFailed: "escalation-handoff-failed", "Escalation handoff failed", Some(Detail);
    AgentRunPanicked: "agent-run-panicked", "Agent run panicked", Some(Detail);
    CrashRecovered: "crash-recovered", "Previous crash recovered", Some(CrashMessageOrDetail);
    StorageWriterHalted: "storage-writer-halted", "Storage writer halted", Some(CrashMessageOrDetail);
    LaneUncollectedCreationSuppressed: "lane-uncollected-creation-suppressed", "Lane creation suppressed due to uncollected lanes", Some(Detail);
    ObserverLagged: "observer-lagged", "Diagnostic observer skipped events", None;
}

const fn entry(
    id: &'static str,
    code: &'static str,
    title: &'static str,
    source: ObservationSource,
    excerpt: Option<ExcerptField>,
) -> Registration {
    Registration {
        producer: Producer::SelfImprovement,
        id,
        code,
        title,
        source,
        excerpt,
    }
}

impl ReportTopic {
    pub const fn subtype(self) -> Option<&'static str> {
        match self {
            Self::RunError { class } => Some(class.as_str()),
            Self::SkillDiagnostic { kind } => Some(kind.as_str()),
            _ => None,
        }
    }

    pub(crate) fn accepts(self, facts: TopicFacts) -> bool {
        match self {
            Self::NoProgress => matches!(facts, TopicFacts::NoProgress { .. }),
            Self::LaneUncollectedCreationSuppressed => {
                matches!(facts, TopicFacts::LaneUncollectedCreationSuppressed { .. })
            }
            Self::ObserverLagged => matches!(facts, TopicFacts::ObserverLagged { .. }),
            _ => facts == TopicFacts::None {},
        }
    }

    pub(crate) fn classifier(self, facts: TopicFacts) -> &'static str {
        match facts {
            TopicFacts::NoProgress { detector, .. } => detector.as_str(),
            _ => self.subtype().unwrap_or_default(),
        }
    }
}
