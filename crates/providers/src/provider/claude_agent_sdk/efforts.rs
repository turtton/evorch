//! What the Claude Code of a launched session says about reasoning effort, and the judgment of
//! an explicit effort against it.
//!
//! The bridge copies the effort data of the CLI's model list into its `ready` frame
//! (`model_efforts`, bounded and without display text). The host judges an explicit effort once
//! per launch against the report of the very session it launched, never against a table, a
//! cached refusal or another run's report. A refusal is made before anything is written to the
//! session; the data, not this module, decides what the model can take. The one thing the
//! report cannot say is what the CLI really puts on the wire: a pair the CLI reports as
//! supported but does not carry as asked is a measured [`ReportedNotCarried`] row of
//! [`super::limits`], refused with the level it would be sent as.

use serde_json::Value;

use super::limits::{PINNED_CLAUDE_CODE, ReportedNotCarried, SDK_EFFORTS};

/// The most rows of the report (the bridge sends at most this many).
const MAX_ROWS: usize = 64;
/// The longest value or resolved id of a row.
const MAX_ID: usize = 128;

/// What one row of the model list says about effort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowEffort {
    /// Neither `supportsEffort` nor `supportedEffortLevels`.
    NoData,
    /// The row's effort fields had a type the bridge does not accept.
    Invalid,
    Fields {
        supports: Option<bool>,
        levels: Option<Vec<&'static str>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortRow {
    /// The model value of the row (an id or an alias such as `sonnet`).
    pub value: String,
    /// The wire model id the row resolves to, when the CLI says so.
    pub resolved: Option<String>,
    pub effort: RowEffort,
}

/// The effort part of a `ready` frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EffortReport {
    /// The frame had no `model_efforts` (a bridge older than this core).
    #[default]
    NotReported,
    /// The field was there but not of the shape this core accepts.
    Invalid,
    Rows(Vec<EffortRow>),
}

fn id_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ID
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '[' | ']' | '-'))
}

fn level_of(text: &str) -> Option<&'static str> {
    SDK_EFFORTS.iter().copied().find(|level| *level == text)
}

fn parse_levels(value: &Value) -> Option<Option<Vec<&'static str>>> {
    match value {
        Value::Null => Some(None),
        Value::Array(items) if items.len() <= SDK_EFFORTS.len() => {
            let mut levels = Vec::new();
            for item in items {
                let level = level_of(item.as_str()?)?;
                if levels.contains(&level) {
                    return None;
                }
                levels.push(level);
            }
            Some(Some(levels))
        }
        _ => None,
    }
}

fn parse_effort(value: Option<&Value>) -> Option<RowEffort> {
    let object = match value {
        None | Some(Value::Null) => return Some(RowEffort::NoData),
        Some(Value::Object(object)) => object,
        Some(_) => return None,
    };
    if object.get("invalid") == Some(&Value::Bool(true)) {
        return Some(RowEffort::Invalid);
    }
    let supports = match object.get("supports") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(supports)) => Some(*supports),
        Some(_) => return None,
    };
    let levels = parse_levels(object.get("levels").unwrap_or(&Value::Null))?;
    Some(RowEffort::Fields { supports, levels })
}

fn parse_row(value: &Value) -> Option<EffortRow> {
    let object = value.as_object()?;
    let row_value = object.get("value")?.as_str()?;
    if !id_ok(row_value) {
        return None;
    }
    let resolved = match object.get("resolved") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if id_ok(id) && id.starts_with("claude-") => Some(id.clone()),
        Some(_) => return None,
    };
    Some(EffortRow {
        value: row_value.to_owned(),
        resolved,
        effort: parse_effort(object.get("effort"))?,
    })
}

impl EffortReport {
    /// Reads the `model_efforts` field of a `ready` frame. A field of the wrong shape is
    /// [`EffortReport::Invalid`]: the frame itself is still good.
    pub fn parse(field: Option<&Value>) -> Self {
        let Some(field) = field.filter(|field| !field.is_null()) else {
            return Self::NotReported;
        };
        let Some(rows) = field.as_array().filter(|rows| rows.len() <= MAX_ROWS) else {
            return Self::Invalid;
        };
        rows.iter()
            .map(parse_row)
            .collect::<Option<Vec<_>>>()
            .map_or(Self::Invalid, Self::Rows)
    }
}

/// Why a report cannot say what a model takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    NotReported,
    NotListed,
    NoEffortFields,
    InvalidFields,
    NoLevels,
}

impl Unusable {
    fn text(self) -> &'static str {
        match self {
            Self::NotReported => "bridge sent no model data",
            Self::NotListed => "model not listed",
            Self::NoEffortFields => "no effort fields",
            Self::InvalidFields => "invalid effort fields",
            Self::NoLevels => "effort without levels",
        }
    }
}

/// What a report says about one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The levels the model takes (possibly none), in the order of [`SDK_EFFORTS`].
    Levels(Vec<&'static str>),
    Unusable(Unusable),
}

impl EffortReport {
    /// The levels the session reports for `model`: the rows whose value is `model` and that
    /// carry effort data, else the rows that resolve to `model` and do. Several rows are
    /// intersected; the match is exact (`[1m]` or a dated id is another model).
    pub fn verdict(&self, model: &str) -> Verdict {
        let rows = match self {
            Self::NotReported => return Verdict::Unusable(Unusable::NotReported),
            Self::Invalid => return Verdict::Unusable(Unusable::InvalidFields),
            Self::Rows(rows) => rows,
        };
        let with_data = |matches: &dyn Fn(&EffortRow) -> bool| -> Vec<&EffortRow> {
            rows.iter()
                .filter(|row| matches(row) && row.effort != RowEffort::NoData)
                .collect()
        };
        let mut chosen = with_data(&|row| row.value == model);
        if chosen.is_empty() {
            chosen = with_data(&|row| row.resolved.as_deref() == Some(model));
        }
        if chosen.is_empty() {
            let listed = rows
                .iter()
                .any(|row| row.value == model || row.resolved.as_deref() == Some(model));
            return Verdict::Unusable(if listed {
                Unusable::NoEffortFields
            } else {
                Unusable::NotListed
            });
        }
        if chosen.iter().any(|row| row.effort == RowEffort::Invalid) {
            return Verdict::Unusable(Unusable::InvalidFields);
        }
        let mut levels: Vec<&'static str> = SDK_EFFORTS.to_vec();
        let mut no_levels = false;
        for row in chosen {
            let RowEffort::Fields {
                supports,
                levels: row_levels,
            } = &row.effort
            else {
                continue;
            };
            match (supports, row_levels) {
                (Some(false), _) => levels.clear(),
                (_, Some(row_levels)) => levels.retain(|level| row_levels.contains(level)),
                (_, None) => no_levels = true,
            }
        }
        if no_levels {
            return Verdict::Unusable(Unusable::NoLevels);
        }
        Verdict::Levels(levels)
    }
}

/// Which refusal a judgment made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalKind {
    /// S1: the session reports the model does not take the level.
    Unsupported,
    /// S2: the session gave no usable data for the model.
    NoData,
    /// S4: the session reports the level but the CLI is measured not to carry it as asked.
    NotCarried,
}

/// An effort refused before anything was written to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    pub kind: RefusalKind,
    /// The whole text, with the backend prefix.
    pub detail: String,
}

impl From<Refused> for crate::ProviderError {
    fn from(refused: Refused) -> Self {
        Self::CapabilityRefused {
            detail: refused.detail,
        }
    }
}

const PREFIX: &str = "Claude Agent SDK backend: ";

/// Said after a refusal made at launch: the attempt sent nothing, and a run that has never sent
/// to its SDK session continues once the effort is changed or removed (a session's effort is
/// fixed, so any other run starts again).
pub(crate) const NOTHING_SENT: &str = " This attempt sent nothing. If the run never sent to its SDK session, change/remove the effort and continue (thread; role/category+reload, message child; re-delegate final reviewer/own-model child); else start a new run (effort fixed).";

fn levels_text(levels: &[&str]) -> String {
    crate::provider::claude::level_list(levels)
}

fn short(text: &str, limit: usize) -> String {
    crate::provider::claude::short(text, limit)
}

/// S3: an effort the SDK's `effort` option cannot express (a syntax check, no model data).
pub(crate) fn syntax_refusal(model: &str, effort: &str) -> String {
    format!(
        "{PREFIX}reasoning effort \"{}\" cannot be sent to {}: SDK effort accepts only {}.{NOTHING_SENT}",
        short(effort, 12),
        short(model, 28),
        SDK_EFFORTS.join("|"),
    )
}

/// How an effort is named where a session's fixed effort is spoken of: `"high"`, or the SDK
/// default when none was asked.
pub(crate) fn effort_name(effort: Option<&str>) -> String {
    effort.map_or_else(
        || "the SDK default".to_owned(),
        |effort| format!("\"{}\"", short(effort, 12)),
    )
}

/// S6-live: the run's live session was started with another effort, and a session's effort is
/// fixed. The text is that of a refusal made before anything was sent; it does not suggest that
/// going back would continue anything (the session may already be gone by then).
pub(crate) fn live_effort_fixed(started_with: Option<&str>, asked: Option<&str>) -> String {
    let asked = effort_name(asked);
    format!(
        "{PREFIX}reasoning effort {asked} was asked, but this run's SDK session was started with {} and a session's effort is fixed; nothing was sent. To use {asked}, start a new run.",
        effort_name(started_with),
    )
}

/// S6-resume: the effort of a saved session differs from the one a resume would run with.
pub(crate) fn resumed_effort_fixed(
    run: &str,
    started_with: Option<&str>,
    asked: Option<&str>,
) -> String {
    format!(
        "The reasoning effort of {run} ({}) differs from {}, the one its session was started with; a session's effort is fixed.",
        effort_name(asked),
        effort_name(started_with),
    )
}

fn unsupported(model: &str, effort: &str, selectable: &[&str]) -> Refused {
    Refused {
        kind: RefusalKind::Unsupported,
        detail: format!(
            "{PREFIX}reasoning effort \"{}\" is not supported by {} (Claude Code {PINNED_CLAUDE_CODE}; selectable: {}).{NOTHING_SENT}",
            short(effort, 12),
            short(model, 28),
            levels_text(selectable),
        ),
    }
}

fn no_data(model: &str, effort: &str, why: Unusable) -> Refused {
    Refused {
        kind: RefusalKind::NoData,
        detail: format!(
            "{PREFIX}reasoning effort \"{}\" not sent: Claude Code {PINNED_CLAUDE_CODE} gave no usable effort data for {} ({}).{NOTHING_SENT}",
            short(effort, 12),
            short(model, 28),
            why.text(),
        ),
    }
}

fn not_carried(
    model: &str,
    effort: &str,
    guard: &ReportedNotCarried,
    selectable: &[&str],
) -> Refused {
    let sends = guard.sent_as.map_or_else(
        || "drops it".to_owned(),
        |actual| format!("sends it as \"{}\"", short(actual, 12)),
    );
    Refused {
        kind: RefusalKind::NotCarried,
        detail: format!(
            "{PREFIX}reasoning effort \"{}\" not sent to {}: Claude Code {PINNED_CLAUDE_CODE} {sends} (measured); selectable: {}.{NOTHING_SENT}",
            short(effort, 12),
            short(model, 28),
            levels_text(selectable),
        ),
    }
}

/// Judges an explicit `effort` for `model` against the report of the session that was launched
/// for it, and the measured differences between a reported and a carried level in `guard`.
/// No effort is never refused: the SDK's default applies (an unusable report is logged).
///
/// # Errors
/// The effort is not one the report allows, or the report cannot say.
pub(crate) fn judge(
    model: &str,
    effort: Option<&str>,
    report: &EffortReport,
    guard: &[ReportedNotCarried],
) -> Result<(), Refused> {
    let verdict = report.verdict(model);
    let Some(effort) = effort else {
        if let Verdict::Unusable(why) = verdict {
            tracing::warn!(
                model,
                why = why.text(),
                "the Claude Code session gave no usable effort data; the SDK default effort applies"
            );
        }
        return Ok(());
    };
    let levels = match verdict {
        Verdict::Levels(levels) => levels,
        Verdict::Unusable(why) => return Err(no_data(model, effort, why)),
    };
    let guards = |level: &str| {
        guard
            .iter()
            .find(|row| row.model == model && row.level == level)
    };
    let selectable: Vec<&'static str> = levels
        .iter()
        .copied()
        .filter(|level| guards(level).is_none())
        .collect();
    if !levels.contains(&effort) {
        return Err(unsupported(model, effort, &selectable));
    }
    match guards(effort) {
        Some(row) => Err(not_carried(model, effort, row, &selectable)),
        None => Ok(()),
    }
}

/// Whose launches [`override_ready_efforts_for_tests`] replaces the report of.
#[cfg(feature = "live-test-endpoints")]
pub enum EffortOverrideTarget {
    /// The inference launches of the run (not its auxiliary sessions, which carry no run id).
    Run(String),
    /// The credential re-check (`reverify`) of the run.
    Reverify(String),
}

#[cfg(feature = "live-test-endpoints")]
type Overrides = Vec<(
    u64,
    EffortOverrideTarget,
    std::collections::VecDeque<Option<Value>>,
)>;

#[cfg(feature = "live-test-endpoints")]
static OVERRIDES: std::sync::Mutex<Overrides> = std::sync::Mutex::new(Vec::new());
#[cfg(feature = "live-test-endpoints")]
static NEXT_OVERRIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(feature = "live-test-endpoints")]
struct OverrideGuard(u64);

#[cfg(feature = "live-test-endpoints")]
impl Drop for OverrideGuard {
    fn drop(&mut self) {
        OVERRIDES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, ..)| *id != self.0);
    }
}

/// Makes the next launches of `target` see `reports` (one per launch, in order; `None` is a
/// `ready` without `model_efforts`) instead of what the CLI said, until the returned guard is
/// dropped. Tests only (the `live-test-endpoints` feature, which no product build carries): it
/// shows how the host judges data a real CLI does not produce.
#[cfg(feature = "live-test-endpoints")]
pub fn override_ready_efforts_for_tests(
    target: EffortOverrideTarget,
    reports: Vec<Option<Value>>,
) -> impl Drop {
    let id = NEXT_OVERRIDE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    OVERRIDES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((id, target, reports.into()));
    OverrideGuard(id)
}

/// The report a test put in place of the CLI's for this launch, if any.
#[cfg(feature = "live-test-endpoints")]
pub(super) fn overridden_report(
    run_id: &str,
    reverify: bool,
    inference: bool,
) -> Option<EffortReport> {
    let mut overrides = OVERRIDES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_, _, reports) = overrides.iter_mut().find(|(_, target, reports)| {
        !reports.is_empty()
            && match target {
                EffortOverrideTarget::Run(id) => inference && !reverify && id == run_id,
                EffortOverrideTarget::Reverify(id) => reverify && id == run_id,
            }
    })?;
    let report = reports.pop_front()?;
    Some(EffortReport::parse(report.as_ref()))
}

#[cfg(test)]
#[path = "efforts_tests.rs"]
mod tests;
