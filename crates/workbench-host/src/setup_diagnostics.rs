//! Closed evidence produced only from the existing settings snapshot, build
//! metadata and a scoped usage-ledger row. No raw evidence is retained here.
use std::{fmt::Write as _, num::NonZeroU64};

use chrono::{DateTime, SecondsFormat, Utc};
use config::binding_change::INITIAL_ROLES;
use issue_report::{
    IssueDraftInput, PublicFacts, ReportTopic, Severity, TopicFacts, registry::SetupProblemClass,
};
use storage::usage::FailedAttempt;
use workbench_protocol::namespaces::{
    diagnostics::SetupFailureClass,
    settings::{SettingsProblem, SettingsSnapshot},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteState {
    Unknown,
    Missing,
    InvalidTarget,
    ResolvedInConfig,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Load {
    #[default]
    Unknown,
    Loaded,
    Invalid,
    Unreadable,
    TooLarge,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Apply {
    #[default]
    Unknown,
    Applied,
    Pending,
    ReloadFailed,
}

pub(crate) type Routes = [RouteState; INITIAL_ROLES.len()];
pub(crate) const UNKNOWN_ROUTES: Routes = [RouteState::Unknown; INITIAL_ROLES.len()];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsEvidence {
    load: Load,
    apply: Apply,
    routes: Routes,
    /// Saved and applied revisions: two readings that render the same text but
    /// come from different settings are different evidence.
    revisions: Option<(String, Option<String>)>,
}

impl Default for SettingsEvidence {
    fn default() -> Self {
        Self {
            load: Load::Unknown,
            apply: Apply::Unknown,
            routes: UNKNOWN_ROUTES,
            revisions: None,
        }
    }
}

impl SettingsEvidence {
    /// The saved revision this reading quoted.
    pub(crate) fn saved_revision(&self) -> Option<&str> {
        self.revisions.as_ref().map(|(saved, _)| saved.as_str())
    }

    pub(crate) fn from_snapshot(snapshot: &SettingsSnapshot, routes: Routes) -> Self {
        let load = match snapshot.problem {
            None => Load::Loaded,
            Some(SettingsProblem::InvalidConfig) => Load::Invalid,
            Some(SettingsProblem::Unreadable) => Load::Unreadable,
            Some(SettingsProblem::DocumentTooLarge) => Load::TooLarge,
        };
        let apply = if snapshot.apply_failure.is_some() {
            Apply::ReloadFailed
        } else {
            match &snapshot.applied_revision {
                Some(applied) if *applied == snapshot.revision => Apply::Applied,
                Some(_) => Apply::Pending,
                None => Apply::Unknown,
            }
        };
        Self {
            load,
            apply,
            routes,
            revisions: Some((
                snapshot.revision.as_str().to_owned(),
                snapshot
                    .applied_revision
                    .as_ref()
                    .map(|applied| applied.as_str().to_owned()),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectedFailure {
    class: SetupFailureClass,
    at: Option<DateTime<Utc>>,
    role: Option<&'static str>,
}

impl SelectedFailure {
    pub(crate) fn from_attempt(row: &FailedAttempt) -> Self {
        use SetupFailureClass as Class;
        let class = match row.failure.as_deref().unwrap_or_default() {
            "Auth" => Class::Auth,
            "Transport" => Class::Transport,
            "Timeout" => Class::Timeout,
            "RateLimited" => Class::RateLimited,
            "Quota" => Class::Quota,
            "InvalidResponse" => Class::InvalidResponse,
            "Server" => Class::Server,
            label => match label.strip_prefix("Http:").and_then(|code| {
                (code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| code.parse::<u16>().ok())
                    .flatten()
            }) {
                Some(401 | 403) => Class::Auth,
                Some(408 | 504) => Class::Timeout,
                Some(429) => Class::RateLimited,
                Some(500..=599) => Class::Server,
                Some(100..=499) => Class::Http,
                _ => Class::Other,
            },
        };
        Self {
            class,
            // The ledger's signed nanosecond range, restricted to Unix-era timestamps.
            at: (row.at_ns >= 0).then(|| DateTime::from_timestamp_nanos(row.at_ns)),
            role: INITIAL_ROLES
                .into_iter()
                .find(|role| Some(*role) == row.role.as_deref()),
        }
    }

    pub(crate) fn class(self) -> SetupFailureClass {
        self.class
    }

    pub(crate) fn at_utc(self) -> Option<String> {
        self.at
            .map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }
}

pub(crate) struct SetupFailureSummary {
    settings: SettingsEvidence,
    incident: Option<SelectedFailure>,
}

impl SetupFailureSummary {
    pub(crate) fn new(settings: SettingsEvidence, incident: Option<SelectedFailure>) -> Self {
        Self { settings, incident }
    }

    pub(crate) fn settings(&self) -> &SettingsEvidence {
        &self.settings
    }

    pub(crate) fn render(&self) -> String {
        let mut text = String::from("evorch setup diagnostic summary\n");
        // Same workspace package version as ServerHello. There is no server
        // revision in that build metadata today; don't try to discover one.
        let version = env!("CARGO_PKG_VERSION")
            .split(['-', '+'])
            .next()
            .unwrap_or_default();
        if version.len() <= 32
            && version
                .split('.')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            let _ = writeln!(text, "Build: {version}");
        }
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        if matches!(
            os,
            "linux" | "macos" | "windows" | "freebsd" | "openbsd" | "netbsd" | "dragonfly"
        ) && matches!(
            arch,
            "x86" | "x86_64" | "arm" | "aarch64" | "riscv64" | "powerpc64" | "s390x"
        ) {
            let _ = writeln!(text, "Platform: {os}/{arch}");
        }
        let load = match self.settings.load {
            Load::Loaded => "Loaded",
            Load::Invalid => "Invalid configuration",
            Load::Unreadable => "Unreadable",
            Load::TooLarge => "Too large",
            Load::Unknown => "Unknown",
        };
        let apply = match self.settings.apply {
            Apply::Applied => "Applied",
            Apply::Pending => "Not yet applied",
            Apply::ReloadFailed => "Reload failed",
            Apply::Unknown => "Unknown",
        };
        let _ = writeln!(text, "Settings read: {load}\nSettings application: {apply}");
        text.push_str("Default role routing (configuration only; no provider checks):\n");
        for (role, route) in INITIAL_ROLES.into_iter().zip(self.settings.routes) {
            let status = match route {
                RouteState::Unknown => "Unknown",
                RouteState::Missing => "Missing",
                RouteState::InvalidTarget => "Invalid target",
                RouteState::ResolvedInConfig => "Resolved in configuration",
            };
            let _ = writeln!(text, "- {role}: {status}");
        }
        if let Some(failure) = self.incident {
            let _ = write!(
                text,
                "Selected failure: {}\nTime (UTC): {}\nRole: {}",
                failure.class().label(),
                failure.at_utc().as_deref().unwrap_or("Unknown"),
                failure.role.unwrap_or("Unknown")
            );
        } else {
            text.push_str("Selected failure: No evidence selected");
        }
        text
    }
}

/// A selected observation takes precedence over settings, even when the
/// observation (quota or rate limiting) is not actionable as a product issue.
pub(crate) fn to_issue_input(
    summary: &SetupFailureSummary,
) -> Result<Option<IssueDraftInput>, issue_report::InvalidInput> {
    use SetupProblemClass as Class;
    let class = if let Some(failure) = summary.incident {
        match failure.class() {
            SetupFailureClass::Auth => Class::ProviderAuth,
            SetupFailureClass::Transport => Class::ProviderTransport,
            SetupFailureClass::Timeout => Class::ProviderTimeout,
            SetupFailureClass::InvalidResponse => Class::ProviderInvalidResponse,
            SetupFailureClass::Server => Class::ProviderServer,
            SetupFailureClass::Http => Class::ProviderHttp,
            SetupFailureClass::Other => Class::ProviderOther,
            SetupFailureClass::RateLimited | SetupFailureClass::Quota => return Ok(None),
        }
    } else {
        match summary.settings.load {
            Load::Invalid => Class::ConfigInvalid,
            Load::Unreadable => Class::ConfigUnreadable,
            Load::TooLarge => Class::ConfigTooLarge,
            _ if summary.settings.apply == Apply::ReloadFailed => Class::ConfigReloadFailed,
            _ if summary
                .settings
                .routes
                .iter()
                .any(|r| matches!(r, RouteState::Missing | RouteState::InvalidTarget)) =>
            {
                Class::RouteUnresolved
            }
            _ => return Ok(None),
        }
    };
    IssueDraftInput::new(
        ReportTopic::SetupDiagnostic { class },
        PublicFacts {
            severity: Severity::Error,
            occurrences: NonZeroU64::MIN,
            topic_facts: TopicFacts::None {},
        },
        None,
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_routing_lists_the_initial_roles_in_order() {
        let text = SetupFailureSummary::new(SettingsEvidence::default(), None).render();
        assert!(
            text.contains(
                "Default role routing (configuration only; no provider checks):\n\
                 - orchestrator: Unknown\n\
                 - explorer: Unknown\n\
                 - worker: Unknown\n\
                 - reviewer: Unknown\n\
                 - web_researcher: Unknown\n\
                 - planner: Unknown\n\
                 - advisor: Unknown\n\
                 - multimodal_looker: Unknown\n\
                 - evaluator: Unknown\n\
                 Selected failure:"
            ),
            "{text}"
        );
    }
}
