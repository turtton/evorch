use std::{fmt::Write, num::NonZeroU64};

use issue_report::{
    IssueDraftInput, LocalSourceText, ProgressDetector, PublicFacts, ReportTopic, Severity,
    TopicFacts,
    registry::{ExcerptField, ObservationSource},
};
use secret_guard::{SecretRedactor, redact_text_to_fixed_point};
use serde_json::Value;
use storage::{
    improvement::{ImprovementObservation, ImprovementSeverity, ImprovementSource},
    issue_submissions::DraftMode,
};

const SAVED_TRUNCATION: &str = "…[truncated]";
const EXCERPT_MAX: usize = 512;
const ELLIPSIS: &str = "…";

/// Select only evidence applicable to the registered origin. Older rows have
/// one stored Diagnostic variant for several kinds; the collector's dedup-key
/// shape distinguishes lifecycle and skill observations from diagnostic events.
pub(super) fn project(obs: &ImprovementObservation, mode: DraftMode) -> Option<IssueDraftInput> {
    let row = &obs.selected;
    let code = row.code.as_str();
    let key = row.dedup_key.as_str();
    let evidence: Value = serde_json::from_str(&row.evidence).ok()?;
    let object = evidence.as_object()?;
    let text = |field| object.get(field).and_then(Value::as_str);
    let subtype = code.split_once(':').map(|(_, subtype)| subtype);
    let mut emitter = "";
    let source = match row.source {
        ImprovementSource::Lesson if key.starts_with("lesson:") => ObservationSource::Lesson,
        ImprovementSource::Diagnostic
            if key
                .strip_prefix("run-error:")
                .and_then(|k| k.strip_prefix(code))
                .is_some_and(|k| k.starts_with(':')) =>
        {
            ObservationSource::RunError
        }
        ImprovementSource::Diagnostic
            if key.starts_with("skill-diag:")
                && subtype.is_some_and(|kind| {
                    key.rsplit_once(':')
                        .is_some_and(|(_, suffix)| suffix == kind)
                        && text("kind") == Some(kind)
                }) =>
        {
            ObservationSource::SkillDiagnostic
        }
        ImprovementSource::Diagnostic
            if matches!(code, "CrashRecovered" | "StorageWriterHalted")
                && (key
                    .strip_prefix("spool:")
                    .and_then(|k| k.strip_prefix(code))
                    .is_some_and(|k| k.starts_with(':'))
                    || code == "CrashRecovered" && key.starts_with("crash:")) =>
        {
            ObservationSource::Diagnostic
        }
        ImprovementSource::Diagnostic => {
            let (source, key_code) = key.strip_prefix("diag:")?.split_once(':')?;
            let key_code = key_code.split(':').next()?;
            if key_code != code
                || text("code").is_some_and(|value| value != code)
                || text("source").is_some_and(|value| value != source)
            {
                return None;
            }
            emitter = source;
            ObservationSource::Diagnostic
        }
        _ => return None,
    };
    let topic = ReportTopic::from_observation(source, code)?;
    let count = |key: &str| -> Option<u32> {
        let raw = object.get("fields")?.get(key)?.as_str()?;
        (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
            .then(|| raw.parse().ok())
            .flatten()
    };
    let topic_facts = match topic {
        ReportTopic::NoProgress => TopicFacts::NoProgress {
            detector: match emitter {
                "budget_tracker" => ProgressDetector::BudgetTracker,
                "escalation_detector" => ProgressDetector::EscalationDetector,
                _ => ProgressDetector::Other,
            },
            count: count("count"),
        },
        ReportTopic::LaneUncollectedCreationSuppressed => {
            TopicFacts::LaneUncollectedCreationSuppressed {
                uncollected_lane_open_count: count("uncollected_lane_open_count"),
                threshold: count("threshold"),
            }
        }
        ReportTopic::ObserverLagged => TopicFacts::ObserverLagged {
            skipped_events: object.get("skipped_events").and_then(Value::as_u64),
        },
        _ => TopicFacts::None {},
    };
    let excerpt = if mode == DraftMode::Confirm {
        match topic.registration().excerpt {
            Some(ExcerptField::Detail) => text("detail"),
            Some(ExcerptField::CrashMessageOrDetail)
                if key.starts_with("spool:") || key.starts_with("crash:") =>
            {
                text("message")
            }
            Some(ExcerptField::CrashMessageOrDetail) => text("detail"),
            Some(ExcerptField::Reason) => text("reason"),
            Some(ExcerptField::Content) => text("content"),
            None => None,
        }
        .and_then(|excerpt| LocalSourceText::new(excerpt.to_owned()).ok())
    } else {
        None
    };
    IssueDraftInput::new(
        topic,
        PublicFacts {
            severity: match row.severity {
                ImprovementSeverity::Info => Severity::Info,
                ImprovementSeverity::Warning => Severity::Warning,
                ImprovementSeverity::Error => Severity::Error,
            },
            occurrences: NonZeroU64::new(obs.occurrences)?,
            topic_facts,
        },
        excerpt,
    )
    .ok()
}

pub(super) fn version() -> String {
    version_for(
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        option_env!("EVORCH_BUILD_REV"),
    )
}

fn version_for(package: &str, os: &str, arch: &str, rev: Option<&str>) -> String {
    let mut version = package
        .split(['-', '+'])
        .next()
        .unwrap_or_default()
        .to_owned();
    if !version
        .split('.')
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        version.clear();
    }
    if matches!(
        os,
        "linux" | "macos" | "windows" | "freebsd" | "openbsd" | "netbsd" | "dragonfly"
    ) && matches!(
        arch,
        "x86" | "x86_64" | "arm" | "aarch64" | "riscv64" | "powerpc64" | "s390x"
    ) {
        let _ = write!(version, " ({os}/{arch})");
    }
    if let Some(rev) = rev.filter(|value| {
        (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        let _ = write!(version, " rev {}", rev.to_ascii_lowercase());
    }
    version
}

fn fixed(redactor: &SecretRedactor, text: &str) -> Option<String> {
    let safe = redact_text_to_fixed_point(redactor, text);
    (!safe.omitted).then_some(safe.text)
}

fn excerpt(redactor: &SecretRedactor, source: &str) -> Option<String> {
    let text = if let Some(open) = source.strip_suffix(SAVED_TRUNCATION) {
        let safe = redactor.redact_streaming(open);
        // If there is no positive evidence that the cut point was masked,
        // the saved tail could contain too little to recognize (e.g. `ey`).
        if !safe.text.ends_with("[REDACTED:partial-credential]") {
            return None;
        }
        safe.text
    } else {
        source.to_owned()
    };
    let sanitized = fixed(redactor, &text)?;
    let normalized: String = sanitized
        .replace("\r\n", "\n")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect();
    // Dropping controls can join a credential. Detect on the full normalized
    // value before either excerpt boundary can remove the matching suffix.
    let safe = fixed(redactor, &normalized)?;
    let third_newline = safe
        .match_indices('\n')
        .nth(2)
        .map_or(safe.len(), |(i, _)| i);
    let end = if safe.len() > EXCERPT_MAX || third_newline < safe.len() {
        let mut end = third_newline.min(EXCERPT_MAX - ELLIPSIS.len());
        while !safe.is_char_boundary(end) {
            end -= 1;
        }
        end
    } else {
        safe.len()
    };
    let mut clipped = safe[..end].trim_end().to_owned();
    if end < safe.len() {
        clipped.push_str(ELLIPSIS);
    }
    (!clipped.trim().is_empty()).then_some(clipped)
}

pub(super) fn render(
    input: &IssueDraftInput,
    mode: DraftMode,
    version: &str,
    redactor: &SecretRedactor,
) -> Option<(String, String)> {
    let topic = input.topic();
    let row = topic.registration();
    let subtype = topic.subtype().unwrap_or_default();
    let title = format!("[evorch] {}{subtype}", row.title);
    let code = if subtype.is_empty() {
        row.code.to_owned()
    } else {
        format!("{}:{subtype}", row.code)
    };
    let facts = input.facts();
    let mut body = format!(
        "Unverified observation\n\n- Code: `{code}`\n- Severity: `{}`\n- Observations: {}\n- Reported using evorch: `{version}`\n",
        facts.severity.as_str(),
        facts.occurrences
    );
    match facts.topic_facts {
        TopicFacts::NoProgress { detector, count } => {
            let _ = writeln!(body, "- Detector: `{}`", detector.as_str());
            if let Some(count) = count {
                let _ = writeln!(body, "- Failures: {count}");
            }
        }
        TopicFacts::LaneUncollectedCreationSuppressed {
            uncollected_lane_open_count,
            threshold,
        } => {
            if let Some(count) = uncollected_lane_open_count {
                let _ = writeln!(body, "- Uncollected lane opens: {count}");
            }
            if let Some(threshold) = threshold {
                let _ = writeln!(body, "- Threshold: {threshold}");
            }
        }
        TopicFacts::ObserverLagged {
            skipped_events: Some(skipped),
        } => {
            let _ = writeln!(body, "- Skipped events: {skipped}");
        }
        _ => {}
    }
    match topic {
        ReportTopic::RunError { .. } => {
            let _ = writeln!(body, "- Class: `{subtype}`");
        }
        ReportTopic::SkillDiagnostic { .. } => {
            let _ = writeln!(body, "- Kind: `{subtype}`");
        }
        ReportTopic::LessonPromoted => body.push_str("- Scope: `harness`\n"),
        _ => {}
    }
    if mode == DraftMode::Confirm
        && let Some(text) = input
            .excerpt()
            .and_then(|text| excerpt(redactor, text.as_str()))
    {
        let fence = "`".repeat(
            3.max(
                text.as_bytes()
                    .split(|b| *b != b'`')
                    .map(|s| s.len())
                    .max()
                    .unwrap_or(0)
                    + 1,
            ),
        );
        let _ = writeln!(
            body,
            "\nExcerpt (local evidence):\n\n{fence}\n{text}\n{fence}"
        );
    }
    if fixed(redactor, &title)? != title || fixed(redactor, &body)? != body {
        return None;
    }
    (title.len() <= 200 && body.len() <= 8 * 1024).then_some((title, body))
}

/// What a person wrote, and the two extras they may attach.
pub(super) struct ManualReport<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub include_environment: bool,
    /// The host-rendered setup summary, attached whole.
    pub summary: Option<&'a str>,
}

/// Controls other than `\n` and `\t` are dropped (also a lone `\r`); `\r\n` becomes `\n`.
fn plain(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

fn fence(text: &str) -> String {
    "`".repeat(
        3.max(
            text.as_bytes()
                .split(|b| *b != b'`')
                .map(|s| s.len())
                .max()
                .unwrap_or(0)
                + 1,
        ),
    )
}

/// The public text of a free-text report: the title as typed (trimmed, no prefix), then
/// what happened, then a rule and the facts the person asked to add. A credential in either
/// is masked, and the masked text must itself be stable under another pass. `None` when the
/// text is empty, would not be safe to show, or is longer than a preview can carry.
pub(super) fn manual(
    report: &ManualReport<'_>,
    version: &str,
    redactor: &SecretRedactor,
) -> Option<(String, String)> {
    let title = plain(report.title).replace('\n', " ");
    let title = title.trim();
    let what = plain(report.body);
    let what = what.trim();
    if title.is_empty() || what.is_empty() {
        return None;
    }
    let mut body = format!("{what}\n\n---\n");
    if report.include_environment {
        let _ = writeln!(body, "- evorch: `{version}`");
    }
    body.push_str("Reported from the evorch GUI.\n");
    if let Some(summary) = report.summary {
        let summary = plain(summary);
        let summary = summary.trim_end();
        let fence = fence(summary);
        let _ = write!(body, "\n### Setup summary\n\n{fence}\n{summary}\n{fence}\n");
    }
    let title = fixed(redactor, title)?;
    let body = fixed(redactor, &body)?;
    if fixed(redactor, &title)? != title || fixed(redactor, &body)? != body {
        return None;
    }
    (title.len() <= 200 && body.len() <= 8 * 1024).then_some((title, body))
}

#[cfg(test)]
mod tests;
