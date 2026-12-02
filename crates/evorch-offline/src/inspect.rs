//! `evorch inspect`: read-only JSON views of the persisted store for harness diagnosis.
//!
//! The store is opened read-only and never migrated, so inspecting a live GUI's
//! database cannot change it. Output is one pretty-printed JSON document on stdout.

use std::path::PathBuf;

use serde_json::{Value, json};
use storage::Database;
use storage::improvement::{ImprovementCandidate, ImprovementStatus};

mod lanes;
use storage::inspect::{
    BlobOptions, BodyCheckScope, DEFAULT_TOP_THREADS, EventScope, InspectBodies,
    InspectEventsOptions, StatsAxis, StatsFilters, StorageSummaryOptions, event_json,
};

pub const USAGE: &str = "usage: evorch inspect [--db <path>] <command>
  candidates [--project <slug>] [--status new|reviewed|dismissed] [--limit <n>]
  candidate <candidate-id>
  run <run-id> [--full | --messages <from>..<to>]   (ordinals count System messages; adds lane_diagnostics)
  events (--run <run-id> | --around <unix-ns> [--window-ms <ms>]) [--limit <n>]
         [--bodies resolved|refs] [--contains <text>]   (refs shows token hash/length, reads no blob)
  storage [--physical] [--top <n>]
  blob <hash-prefix, 12+ hex digits> [--content] [--ref-offset <n>] [--ref-limit <n>]
  check-bodies [--run <run-id> | --thread <thread-id>] [--verify]
  stats <tools|requests|events> [--since <unix-ns>] [--until <unix-ns>] [--project <id>]
        [--role <role>] [--model <model>] [--format json|table]
                  (window [since, until), default the 24 hours before now; one axis per call)
The default database is <user-config-dir>/evorch-events.db, the GUI's store.";

const DEFAULT_WINDOW_MS: i64 = 5_000;
const DEFAULT_LIMIT: usize = 200;
const NANOS_PER_DAY: i64 = 86_400_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectCommand {
    Candidates {
        project: Option<String>,
        status: Option<ImprovementStatus>,
        limit: usize,
    },
    Candidate(String),
    Run {
        run_id: String,
        full: bool,
        /// Only these messages (stored ordinals, System messages included).
        messages: Option<std::ops::Range<usize>>,
    },
    Events {
        scope: Scope,
        limit: usize,
        bodies: InspectBodies,
        contains: Option<String>,
    },
    /// Where the database's bytes go; `physical` adds the slow page-level walk.
    Storage {
        physical: bool,
        top: usize,
    },
    /// One content blob by hash prefix; `content` shows the whole body.
    Blob {
        prefix: String,
        options: BlobOptions,
    },
    /// Integrity of content blobs against their owners; exit status 1 when it fails.
    CheckBodies {
        scope: BodyCheckScope,
        verify: bool,
    },
    /// Counts and provider metrics across runs for one axis; `None` bounds are the defaults
    /// of [`resolve_window`].
    Stats {
        axis: StatsAxis,
        since_ns: Option<i64>,
        until_ns: Option<i64>,
        project: Option<String>,
        role: Option<String>,
        model: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Run(String),
    Around { at_ns: i64, window_ms: i64 },
}

/// How a finished document is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Json,
    /// A text table; `stats` only.
    Table,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectArgs {
    pub db: Option<PathBuf>,
    pub command: InspectCommand,
    pub format: OutputFormat,
}

/// Parses everything after `evorch`, starting with `inspect`.
pub fn parse_args(argv: impl Iterator<Item = String>) -> Result<InspectArgs, String> {
    let mut argv = argv.peekable();
    if argv.next().as_deref() != Some("inspect") {
        return Err(USAGE.into());
    }
    let mut db = None;
    if argv.peek().map(String::as_str) == Some("--db") {
        argv.next();
        db = Some(PathBuf::from(argv.next().ok_or(USAGE)?));
    }
    let command = argv.next().ok_or(USAGE)?;
    let mut positional = Vec::new();
    let mut flags = std::collections::BTreeMap::new();
    let mut full = false;
    let mut physical = false;
    let mut content = false;
    let mut verify = false;
    let mut format = OutputFormat::Json;
    while let Some(arg) = argv.next() {
        if arg == "--full" {
            full = true;
        } else if arg == "--physical" {
            physical = true;
        } else if arg == "--content" {
            content = true;
        } else if arg == "--verify" {
            verify = true;
        } else if arg.starts_with("--") {
            let value = argv.next().ok_or(USAGE)?;
            if flags.insert(arg, value).is_some() {
                return Err(USAGE.into());
            }
        } else {
            positional.push(arg);
        }
    }
    let mut take = |flag: &str| flags.remove(flag);
    let limit = |value: Option<String>| -> Result<usize, String> {
        value.map_or(Ok(DEFAULT_LIMIT), |value| {
            value
                .parse::<usize>()
                .ok()
                .filter(|limit| *limit > 0)
                .ok_or_else(|| format!("--limit must be a positive integer\n{USAGE}"))
        })
    };
    if physical && command != "storage"
        || content && command != "blob"
        || verify && command != "check-bodies"
    {
        return Err(USAGE.into());
    }
    let command = match (command.as_str(), positional.as_slice(), full) {
        ("candidates", [], false) => InspectCommand::Candidates {
            project: take("--project"),
            status: take("--status")
                .map(|status| {
                    serde_json::from_value(Value::String(status))
                        .map_err(|_| format!("unknown --status\n{USAGE}"))
                })
                .transpose()?,
            limit: limit(take("--limit"))?,
        },
        ("candidate", [id], false) => InspectCommand::Candidate(id.clone()),
        ("run", [run_id], full) => {
            let messages = take("--messages")
                .map(|range| {
                    let parsed = range.split_once("..").and_then(|(from, to)| {
                        Some(from.parse::<usize>().ok()?..to.parse::<usize>().ok()?)
                    });
                    parsed
                        .filter(|range| range.start < range.end && !full)
                        .ok_or_else(|| {
                            format!("--messages must be <from>..<to> (from < to), not with --full\n{USAGE}")
                        })
                })
                .transpose()?;
            InspectCommand::Run {
                run_id: run_id.clone(),
                full,
                messages,
            }
        }
        ("events", [], false) => {
            let scope = match (take("--run"), take("--around")) {
                (Some(run_id), None) => Scope::Run(run_id),
                (None, Some(at)) => Scope::Around {
                    at_ns: at
                        .parse()
                        .map_err(|_| format!("--around must be Unix nanoseconds\n{USAGE}"))?,
                    window_ms: take("--window-ms").map_or(Ok(DEFAULT_WINDOW_MS), |ms| {
                        ms.parse::<i64>()
                            .ok()
                            .filter(|ms| *ms >= 0)
                            .ok_or_else(|| format!("--window-ms must be non-negative\n{USAGE}"))
                    })?,
                },
                _ => return Err(USAGE.into()),
            };
            InspectCommand::Events {
                scope,
                limit: limit(take("--limit"))?,
                bodies: match take("--bodies").as_deref() {
                    None | Some("resolved") => InspectBodies::Resolved,
                    Some("refs") => InspectBodies::Refs,
                    Some(_) => return Err(format!("--bodies must be resolved or refs\n{USAGE}")),
                },
                contains: take("--contains"),
            }
        }
        ("storage", [], false) => InspectCommand::Storage {
            physical,
            top: take("--top").map_or(Ok(DEFAULT_TOP_THREADS), |value| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|top| *top > 0)
                    .ok_or_else(|| format!("--top must be a positive integer\n{USAGE}"))
            })?,
        },
        ("blob", [prefix], false) => {
            let number = |flag: &str, value: Option<String>, default: usize, min: usize| {
                value.map_or(Ok(default), |value| {
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|number| *number >= min)
                        .ok_or_else(|| format!("{flag} must be an integer >= {min}\n{USAGE}"))
                })
            };
            InspectCommand::Blob {
                prefix: prefix.clone(),
                options: BlobOptions {
                    full_content: content,
                    reference_offset: number("--ref-offset", take("--ref-offset"), 0, 0)?,
                    reference_limit: number(
                        "--ref-limit",
                        take("--ref-limit"),
                        storage::inspect::DEFAULT_REFERENCES_LISTED,
                        1,
                    )?,
                },
            }
        }
        ("check-bodies", [], false) => InspectCommand::CheckBodies {
            scope: match (take("--run"), take("--thread")) {
                (None, None) => BodyCheckScope::All,
                (Some(run), None) => BodyCheckScope::Run(run),
                (None, Some(thread)) => BodyCheckScope::Thread(thread),
                (Some(_), Some(_)) => return Err(USAGE.into()),
            },
            verify,
        },
        ("stats", [axis], false) => {
            let axis = StatsAxis::parse(axis)
                .ok_or_else(|| format!("stats axis must be tools, requests or events\n{USAGE}"))?;
            let bound = |flag: &str, value: Option<String>| -> Result<Option<i64>, String> {
                value
                    .map(|value| {
                        value
                            .parse::<i64>()
                            .ok()
                            .filter(|ns| *ns >= 0)
                            .ok_or_else(|| {
                                format!("{flag} must be non-negative Unix nanoseconds\n{USAGE}")
                            })
                    })
                    .transpose()
            };
            format = match take("--format").as_deref() {
                None | Some("json") => OutputFormat::Json,
                Some("table") => OutputFormat::Table,
                Some(_) => return Err(format!("--format must be json or table\n{USAGE}")),
            };
            InspectCommand::Stats {
                axis,
                since_ns: bound("--since", take("--since"))?,
                until_ns: bound("--until", take("--until"))?,
                project: take("--project"),
                role: take("--role"),
                model: take("--model"),
            }
        }
        _ => return Err(USAGE.into()),
    };
    if !flags.is_empty() {
        return Err(USAGE.into());
    }
    Ok(InspectArgs {
        db,
        command,
        format,
    })
}

/// The window `[since, until)` of `stats`: `until` defaults to `now_ns` and `since` to a day
/// before `until`.
///
/// # Errors
/// An empty or reversed window.
pub fn resolve_window(
    since_ns: Option<i64>,
    until_ns: Option<i64>,
    now_ns: i64,
) -> Result<(i64, i64), String> {
    let until = until_ns.unwrap_or(now_ns);
    let since = since_ns.unwrap_or_else(|| until.saturating_sub(NANOS_PER_DAY).max(0));
    if since >= until {
        return Err(format!(
            "the window is empty or reversed: --since {since} must be before --until {until}"
        ));
    }
    Ok((since, until))
}

fn now_ns() -> Result<i64, String> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "the system clock is before 1970".to_owned())?;
    i64::try_from(elapsed.as_nanos()).map_err(|_| "the system clock is out of range".to_owned())
}

/// Runs a parsed command and returns the JSON document to print.
pub fn run(args: InspectArgs) -> Result<Value, String> {
    let path = match args.db {
        Some(path) => path,
        None => config::user_config_dir()
            .ok_or("cannot resolve the user config dir; pass --db")?
            .join("evorch-events.db"),
    };
    if !path.is_file() {
        return Err(format!("database not found: {}", path.display()));
    }
    // `open_for_inspection` creates a missing lease file; an inspection must not add a file
    // next to the database, so a database that has none is refused first.
    let lease = lease_path(&path)?;
    if !lease.is_file() {
        return Err(format!(
            "no maintenance lease file {} next to the database; inspecting would have to create it. \
             Start current evorch once and exit cleanly, or create the file yourself (empty, mode 0600)",
            lease.display()
        ));
    }
    let db = Database::open_for_inspection(&path).map_err(|error| error.to_string())?;
    let result = match args.command {
        InspectCommand::Candidates {
            project,
            status,
            limit,
        } => {
            let candidates = db
                .inspect_candidates(project.as_deref(), status, limit)
                .map_err(|error| error.to_string())?;
            json!({ "candidates": candidates.iter().map(candidate_json).collect::<Vec<_>>() })
        }
        InspectCommand::Candidate(id) => {
            let candidate = db
                .improvement_candidate(&id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("candidate not found: {id}"))?;
            let mut value = candidate_json(&candidate);
            value["next"] = json!(next_steps(&candidate));
            value
        }
        InspectCommand::Run {
            run_id,
            full,
            messages,
        } => {
            let detail = match messages {
                Some(range) => storage::inspect::RunDetail::Messages(range),
                None if full => storage::inspect::RunDetail::Full,
                None => storage::inspect::RunDetail::Summary,
            };
            db.read_snapshot(|db| {
                let mut document = db.inspect_run_detail(&run_id, detail)?;
                lanes::attach(db, &run_id, &mut document)?;
                Ok(document)
            })
            .map_err(|error| error.to_string())?
        }
        InspectCommand::Events {
            scope,
            limit,
            bodies,
            contains,
        } => {
            let options = InspectEventsOptions {
                bodies,
                contains: contains.as_deref(),
            };
            let scope_value;
            let (events, truncated) = match &scope {
                Scope::Run(run_id) => {
                    scope_value = json!({ "run_id": run_id });
                    db.inspect_events_with(EventScope::Run(run_id), limit, options)
                }
                Scope::Around { at_ns, window_ms } => {
                    let window_ns = window_ms.saturating_mul(1_000_000);
                    let (from_ns, to_ns) = (
                        at_ns.saturating_sub(window_ns),
                        at_ns.saturating_add(window_ns),
                    );
                    scope_value = json!({ "from_ns": from_ns, "to_ns": to_ns });
                    db.inspect_events_with(EventScope::Window { from_ns, to_ns }, limit, options)
                }
            }
            .map_err(|error| error.to_string())?;
            json!({
                "scope": scope_value,
                "truncated_older": truncated,
                "events": events.iter().map(event_json).collect::<Vec<_>>(),
            })
        }
        InspectCommand::Storage { physical, top } => db
            .storage_summary(&path, StorageSummaryOptions { top, physical })
            .map_err(|error| error.to_string())?,
        InspectCommand::Blob { prefix, options } => db
            .inspect_blob(&prefix, options)
            .map_err(|error| error.to_string())?,
        InspectCommand::CheckBodies { scope, verify } => db
            .inspect_check_bodies(&scope, verify)
            .map_err(|error| error.to_string())?,
        InspectCommand::Stats {
            axis,
            since_ns,
            until_ns,
            project,
            role,
            model,
        } => {
            let (since_ns, until_ns) = resolve_window(since_ns, until_ns, now_ns()?)?;
            db.inspect_stats(
                axis,
                &StatsFilters {
                    since_ns,
                    until_ns,
                    project,
                    role,
                    model,
                },
            )
            .map_err(|error| error.to_string())?
        }
    };
    Ok(json!({ "db": path.display().to_string(), "result": result }))
}

/// Whether a finished command reports a failure in its result (`check-bodies` finding
/// a problem): the document is still printed, and the process exits with status 1.
pub fn reports_failure(document: &Value) -> bool {
    document["result"]["ok"] == Value::Bool(false)
}

/// The maintenance lease of `database`: `<canonical path>.maintenance-lock`, the path
/// writers and offline maintenance share.
fn lease_path(database: &std::path::Path) -> Result<PathBuf, String> {
    let canonical = database.canonicalize().map_err(|error| error.to_string())?;
    let mut name = canonical.into_os_string();
    name.push(".maintenance-lock");
    Ok(name.into())
}

fn candidate_json(candidate: &ImprovementCandidate) -> Value {
    let mut value = serde_json::to_value(candidate).unwrap_or(Value::Null);
    // Evidence is stored as text; expand it when it is the collector's JSON object.
    if let Ok(evidence @ Value::Object(_)) = serde_json::from_str::<Value>(&candidate.evidence) {
        value["evidence"] = evidence;
    }
    value
}

/// Follow-up commands that lead from a candidate back to its runs and events.
fn next_steps(candidate: &ImprovementCandidate) -> Vec<String> {
    let mut runs: Vec<&str> = candidate.run_id.iter().map(String::as_str).collect();
    for run in &candidate.recent_run_ids {
        if !runs.contains(&run.as_str()) {
            runs.push(run);
        }
    }
    let mut steps: Vec<String> = runs
        .iter()
        .map(|run| format!("evorch inspect run {run}"))
        .collect();
    if let Some(run) = runs.first() {
        steps.push(format!("evorch inspect events --run {run}"));
    }
    if let Some(at) = serde_json::from_str::<Value>(&candidate.evidence)
        .ok()
        .and_then(|evidence| evidence["observed_at_ns"].as_u64())
    {
        steps.push(format!("evorch inspect events --around {at}"));
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<InspectArgs, String> {
        parse_args(
            ["inspect"]
                .into_iter()
                .chain(args.iter().copied())
                .map(String::from),
        )
    }

    #[test]
    fn the_default_window_is_the_day_before_now_and_bounds_are_checked() {
        let day = NANOS_PER_DAY;
        assert_eq!(resolve_window(None, None, 3 * day), Ok((2 * day, 3 * day)));
        assert_eq!(
            resolve_window(None, Some(day + 5), 9 * day),
            Ok((5, day + 5))
        );
        // Before the epoch there is nothing to read, so the default stops at 0.
        assert_eq!(resolve_window(None, Some(10), 9 * day), Ok((0, 10)));
        assert_eq!(resolve_window(Some(7), Some(9), 0), Ok((7, 9)));
        for (since, until) in [(Some(9), Some(9)), (Some(10), Some(9)), (None, Some(0))] {
            assert!(
                resolve_window(since, until, day).is_err(),
                "{since:?}..{until:?}"
            );
        }
    }

    #[test]
    fn stats_takes_one_axis_and_its_own_flags_only() {
        let args = parse(&[
            "stats", "requests", "--since", "5", "--role", "worker", "--model", "m", "--format",
            "table",
        ])
        .unwrap();
        assert_eq!(args.format, OutputFormat::Table);
        assert_eq!(
            args.command,
            InspectCommand::Stats {
                axis: StatsAxis::Requests,
                since_ns: Some(5),
                until_ns: None,
                project: None,
                role: Some("worker".into()),
                model: Some("m".into()),
            }
        );
        assert_eq!(
            parse(&["stats", "tools"]).unwrap().format,
            OutputFormat::Json
        );
        for bad in [
            &["stats"][..],
            &["stats", "runs"],
            &["stats", "tools", "events"],
            &["stats", "tools", "--since", "-1"],
            &["stats", "tools", "--until", "soon"],
            &["stats", "tools", "--format", "yaml"],
            &["stats", "tools", "--limit", "5"],
            &["events", "--run", "r", "--format", "table"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
