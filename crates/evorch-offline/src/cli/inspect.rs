//! `evorch inspect ...`: read-only diagnostics (see [`crate::inspect`]).
use std::process::ExitCode;

use serde_json::Value;

use crate::inspect::OutputFormat;

pub fn main(argv: Vec<String>) -> ExitCode {
    let parsed = crate::inspect::parse_args(argv.into_iter());
    let format = parsed
        .as_ref()
        .map_or(OutputFormat::Json, |args| args.format);
    let result = parsed.and_then(crate::inspect::run);
    let failed = result.as_ref().is_ok_and(crate::inspect::reports_failure);
    match result.and_then(|value| match format {
        OutputFormat::Json => {
            serde_json::to_string_pretty(&value).map_err(|error| error.to_string())
        }
        OutputFormat::Table => stats_table(&value),
    }) {
        Ok(text) => {
            println!("{text}");
            if failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
    }
}

/// A cell for a number that may be missing: `-` when it is `null`, whole numbers as they
/// are and fractions with one decimal.
fn number(value: &Value) -> String {
    match value {
        Value::Null => "-".to_owned(),
        Value::Number(number) => match number.as_i64() {
            Some(whole) => whole.to_string(),
            None => format!("{:.1}", number.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn percent(value: &Value) -> String {
    value
        .as_f64()
        .map_or_else(|| "-".to_owned(), |rate| format!("{:.1}%", rate * 100.0))
}

/// The columns of an axis: a header and how to read the cell from a row.
type Column = (&'static str, fn(&Value) -> String);

fn columns(axis: &str) -> Result<Vec<Column>, String> {
    Ok(match axis {
        "tools" => vec![
            ("role", |row| number(&row["role"])),
            ("scope", |row| number(&row["scope"])),
            ("tool", |row| number(&row["tool"])),
            ("calls", |row| number(&row["calls"])),
            ("runs", |row| number(&row["runs"])),
        ],
        "events" => vec![
            ("kind", |row| number(&row["kind"])),
            ("subkind", |row| number(&row["subkind"])),
            ("count", |row| number(&row["count"])),
        ],
        "requests" => vec![
            ("provider", |row| number(&row["provider"])),
            ("model", |row| number(&row["model"])),
            ("attempts", |row| number(&row["attempts"])),
            ("failed", |row| number(&row["failed"])),
            ("fail%", |row| percent(&row["failure_rate"])),
            ("ttft n", |row| number(&row["ttft_ms"]["count"])),
            ("ttft p50", |row| number(&row["ttft_ms"]["p50"])),
            ("ttft p90", |row| number(&row["ttft_ms"]["p90"])),
            ("dur p50", |row| number(&row["duration_ms"]["p50"])),
            ("dur p90", |row| number(&row["duration_ms"]["p90"])),
            ("usage n", |row| number(&row["input_tokens"]["count"])),
            ("in", |row| number(&row["input_tokens"]["sum"])),
            ("out", |row| number(&row["output_tokens"]["sum"])),
            ("cache read", |row| number(&row["cache_read_tokens"]["sum"])),
            ("reason n", |row| number(&row["reasoning_tokens"]["count"])),
            ("reason", |row| number(&row["reasoning_tokens"]["sum"])),
            ("tok/s n", |row| {
                number(&row["output_tokens_per_second"]["count"])
            }),
            ("tok/s", |row| {
                number(&row["output_tokens_per_second"]["value"])
            }),
            ("ctx", |row| number(&row["context_tokens"])),
        ],
        other => return Err(format!("no table for axis {other}")),
    })
}

/// The `stats` document as aligned text: the window and filters, one line per row in the
/// order of the document, and the notes. Keys, counts and numbers only, like the JSON.
fn stats_table(document: &Value) -> Result<String, String> {
    let result = &document["result"];
    let axis = result["axis"]
        .as_str()
        .ok_or("--format table is for the stats command")?;
    let columns = columns(axis)?;
    let rows = result["rows"]
        .as_array()
        .ok_or("stats result has no rows")?;
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| columns.iter().map(|(_, cell)| cell(row)).collect())
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(index, (header, _))| {
            cells
                .iter()
                .map(|row| row[index].chars().count())
                .chain([header.chars().count()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_owned()
    };
    let filter = |name: &str| number(&result["filters"][name]);
    let mut out = vec![
        format!("db: {}", number(&document["db"])),
        format!(
            "stats {axis}: window [{}, {}) ns  project={} role={} model={}",
            number(&result["window"]["since_ns"]),
            number(&result["window"]["until_ns"]),
            filter("project"),
            filter("role"),
            filter("model"),
        ),
        line(columns.iter().map(|(header, _)| *header).collect()),
    ];
    out.extend(
        cells
            .iter()
            .map(|row| line(row.iter().map(String::as_str).collect())),
    );
    for note in result["notes"].as_array().into_iter().flatten() {
        out.push(format!("note: {}", number(note)));
    }
    Ok(out.join("\n"))
}
