//! Compares what the storage writer stores for a fixed, seeded corpus of tool events.
//!
//! The corpus has the size and form distribution of the `ToolStarted` / `ToolCompleted` rows
//! of one day-scale window of a real database (stored plaintext bands, inline and tokenized),
//! plus control rows that must not change. It goes through the real writer of this build into a
//! fresh file database; the example then prints, as JSON lines, the stored bytes per
//! `kind, subkind, body_format, typeof(payload)`, the blob and reference counters, a digest of
//! the decoded events, the writer CPU time and the CPU time of full reads.
//!
//! Run the same binary built from two commits on the same `--seed` and `--scale-div` and
//! compare. Use `--release`.
//!
//! `--db PATH` must not exist (nor `PATH-wal`, `PATH-shm`, `PATH-journal`): the example creates it
//! and never opens, writes or removes an existing database. Its other databases (the calibration
//! database, and the extra `--writes` samples) live in private temporary directories that are
//! removed at the end.
//!
//! `tool_event_threshold_measure --db PATH [--seed 1] [--scale-div 10] [--reads 5] [--writes 1]`

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use event_bus::{Event, EventKind, EventMeta, MessageEvent, ToolEvent};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use storage::{Database, DeferredRow, Storage, StorageConfig, for_each_event_ordered_deferred};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[rustfmt::skip]
const WORDS: &[&str] = &[
    "src", "crates", "storage", "repo", "event", "payload", "fn", "let", "mut", "match", "Some", "None",
    "return", "error", "warning", "unused", "variable", "cargo", "build", "test", "running", "passed",
    "failed", "ok", "assert", "thread", "main", "panicked", "at", "note", "help", "consider", "borrowing",
    "mod", "use", "pub", "struct", "impl", "trait", "where", "async", "await", "tokio", "serde", "json",
    "path", "file", "line", "column", "diff", "index", "commit", "branch", "origin", "merge", "status",
    "modified", "untracked", "changes", "staged", "docs", "README", "config", "toml", "lock", "target",
    "debug", "release", "profile", "compiling", "finished", "dev", "optimized", "unoptimized", "tests",
    "grep", "found", "matches", "pattern", "directory", "workspace", "package", "version", "features",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// Source-like text of exactly `len` bytes: words, paths, line numbers and short hex ids.
fn text(rng: &mut Rng, len: usize) -> String {
    let mut out = String::with_capacity(len + 16);
    while out.len() < len {
        match rng.below(10) {
            0 => out.push_str(&format!("{:08x}", rng.next() as u32)),
            1 => out.push_str(&format!("{}:{}", rng.below(4000), rng.below(120))),
            2 => out.push_str(&format!(
                "crates/{}/src/{}.rs",
                WORDS[rng.below(WORDS.len() as u64) as usize],
                WORDS[rng.below(WORDS.len() as u64) as usize]
            )),
            _ => out.push_str(WORDS[rng.below(WORDS.len() as u64) as usize]),
        }
        out.push(' ');
    }
    out.truncate(len);
    out
}

/// Strings of this length or more would become shared bodies; longer padding is split.
const INLINE_STRING_MAX: usize = 1800;

/// `len` bytes of text as one string, or as an array of strings that each stay inline.
fn padded(rng: &mut Rng, len: usize) -> Value {
    if len < INLINE_STRING_MAX {
        return Value::String(text(rng, len));
    }
    let mut parts = Vec::new();
    let mut left = len;
    while left > 0 {
        let part = left.min(INLINE_STRING_MAX - 1);
        parts.push(Value::String(text(rng, part)));
        left -= part;
    }
    Value::Array(parts)
}

#[derive(Clone, Copy, PartialEq)]
enum Form {
    /// The whole event is stored inline (`body_format = 0`).
    Inline,
    /// A string above the token threshold becomes a shared body (`body_format = 1`).
    Tokenized,
}

#[derive(Clone, Copy)]
enum What {
    Started,
    Completed,
    /// Controls: events that must be stored as before.
    ShellJobOutput,
    ApprovalRequested,
    MessageCompleted,
}

struct Stratum {
    label: &'static str,
    what: What,
    form: Form,
    /// Stored plaintext bytes, from (inclusive) to (exclusive).
    from: usize,
    to: usize,
    /// Rows of one real window (about 1.511 days), divided by `--scale-div`.
    window_rows: u64,
}

/// Rows of `ToolStarted` / `ToolCompleted` of the real window, by stored bytes of the TEXT payload
/// (before this change) and by form; the `2048` strata were over 2 KiB and already a BLOB.
#[rustfmt::skip]
const STRATA: &[Stratum] = &[
    s("start-inline-128", What::Started, Form::Inline, 128, 256, 823),
    s("start-inline-256", What::Started, Form::Inline, 256, 512, 10260),
    s("start-inline-512", What::Started, Form::Inline, 512, 1024, 7408),
    s("start-inline-1024", What::Started, Form::Inline, 1024, 2048, 1709),
    s("start-inline-2048", What::Started, Form::Inline, 2048, 6000, 431),
    s("start-tokenized-256", What::Started, Form::Tokenized, 256, 512, 908),
    s("start-tokenized-512", What::Started, Form::Tokenized, 512, 1024, 140),
    s("start-tokenized-1024", What::Started, Form::Tokenized, 1024, 2048, 31),
    s("start-tokenized-2048", What::Started, Form::Tokenized, 2048, 3000, 31),
    s("done-inline-128", What::Completed, Form::Inline, 128, 256, 767),
    s("done-inline-256", What::Completed, Form::Inline, 256, 512, 1261),
    s("done-inline-512", What::Completed, Form::Inline, 512, 1024, 4012),
    s("done-inline-1024", What::Completed, Form::Inline, 1024, 2048, 3586),
    s("done-inline-2048", What::Completed, Form::Inline, 2048, 6000, 1093),
    s("done-tokenized-256", What::Completed, Form::Tokenized, 256, 512, 6891),
    s("done-tokenized-512", What::Completed, Form::Tokenized, 512, 1024, 3888),
    s("done-tokenized-1024", What::Completed, Form::Tokenized, 1024, 2048, 218),
    s("done-tokenized-2048", What::Completed, Form::Tokenized, 2048, 3000, 35),
    // Controls: no change expected whatever their size.
    s("control-shell-job-output", What::ShellJobOutput, Form::Inline, 600, 800, 4000),
    s("control-approval-requested", What::ApprovalRequested, Form::Inline, 600, 800, 4000),
    s("control-message-completed", What::MessageCompleted, Form::Inline, 600, 1900, 4000),
];

const fn s(
    label: &'static str,
    what: What,
    form: Form,
    from: usize,
    to: usize,
    window_rows: u64,
) -> Stratum {
    Stratum {
        label,
        what,
        form,
        from,
        to,
        window_rows,
    }
}

struct Calibration {
    /// Stored bytes of a tokenized `ToolStarted` / `ToolCompleted` row with no padding.
    started_skeleton: usize,
    completed_skeleton: usize,
}

fn meta(index: u64) -> EventMeta {
    EventMeta {
        schema_version: event_bus::SCHEMA_VERSION,
        monotonic: Duration::from_micros(index),
        wall_clock: UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(index),
    }
}

fn kind_len(kind: &EventKind) -> usize {
    serde_json::to_string(kind).map_or(0, |text| text.len())
}

fn started(run: &str, call: &str, input: Value) -> EventKind {
    ToolEvent::ToolStarted {
        tool_name: "shell".into(),
        call_id: call.into(),
        input: Some(input),
        run_id: Some(run.into()),
        parent_call_id: None,
    }
    .into()
}

fn completed(run: &str, call: &str, output: String, detail: Option<Value>) -> EventKind {
    ToolEvent::ToolCompleted {
        tool_name: "shell".into(),
        call_id: call.into(),
        is_error: false,
        output: Some(output),
        detail,
        run_id: Some(run.into()),
        parent_call_id: None,
    }
    .into()
}

fn event_for(
    rng: &mut Rng,
    stratum: &Stratum,
    run: &str,
    call: &str,
    stored: usize,
    calibration: &Calibration,
) -> EventKind {
    match (stratum.what, stratum.form) {
        (What::Started, Form::Inline) => {
            let base = kind_len(&started(run, call, json!({ "command": "" })));
            let pad = stored.saturating_sub(base);
            started(run, call, json!({ "command": padded(rng, pad) }))
        }
        (What::Completed, Form::Inline) => {
            let base = kind_len(&completed(run, call, String::new(), None));
            let pad = stored.saturating_sub(base);
            if pad < INLINE_STRING_MAX {
                completed(run, call, text(rng, pad), None)
            } else {
                let detail = json!({ "lines": padded(rng, pad) });
                completed(run, call, String::new(), Some(detail))
            }
        }
        (What::Started, Form::Tokenized) => {
            let long = 2100 + rng.below(800) as usize;
            let pad = stored.saturating_sub(calibration.started_skeleton);
            started(
                run,
                call,
                json!({ "command": text(rng, long), "note": padded(rng, pad) }),
            )
        }
        (What::Completed, Form::Tokenized) => {
            let long = 2100 + rng.below(800) as usize;
            let pad = stored.saturating_sub(calibration.completed_skeleton);
            completed(
                run,
                call,
                text(rng, long),
                Some(json!({ "note": padded(rng, pad) })),
            )
        }
        (What::ShellJobOutput, _) => ToolEvent::ShellJobOutput {
            job_uid: None,
            job_id: "job-0".into(),
            call_id: Some(call.into()),
            run_id: Some(run.into()),
            offset: 0,
            chunk: text(rng, stored.saturating_sub(120)),
            status: "running".into(),
            exit_code: None,
        }
        .into(),
        (What::ApprovalRequested, _) => ToolEvent::ApprovalRequested {
            tool_name: "shell".into(),
            call_id: call.into(),
            correlation: None,
            input: Some(json!({ "command": text(rng, stored.saturating_sub(100)) })),
        }
        .into(),
        (What::MessageCompleted, _) => MessageEvent::MessageCompleted {
            run_id: run.into(),
            text: text(rng, stored.saturating_sub(80)),
        }
        .into(),
    }
}

/// The stored bytes of a tokenized skeleton without padding, read back through the deferred
/// reader (the token strings are in place), so the corpus does not depend on token internals.
fn calibrate(dir: &Path) -> Result<Calibration> {
    let config = StorageConfig {
        db_path: dir.join("calibration.db"),
        ..Default::default()
    };
    drop(Database::open(&config)?);
    let connection = Connection::open(&config.db_path)?;
    connection.execute(
        "INSERT INTO sessions (id, status, created_at_ns, updated_at_ns) VALUES ('m', 'running', 0, 0)",
        [],
    )?;
    drop(connection);
    let mut rng = Rng(7);
    {
        let storage = Storage::open(config.clone())?;
        let handle = storage.handle();
        let events = [
            started(
                "calibration",
                "a",
                json!({ "command": text(&mut rng, 2500), "note": "" }),
            ),
            completed(
                "calibration",
                "b",
                text(&mut rng, 2500),
                Some(json!({ "note": "" })),
            ),
        ];
        for (index, kind) in events.into_iter().enumerate() {
            handle.append_event(
                Some("m"),
                &Event {
                    meta: meta(index as u64),
                    kind,
                },
            )?;
        }
    }
    let connection =
        Connection::open_with_flags(&config.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut lengths = Vec::new();
    for_each_event_ordered_deferred(&connection, i64::MAX, |row| {
        if let DeferredRow::Event(event) = row {
            lengths.push(kind_len(&event.event.kind));
        }
    })?;
    let [started_skeleton, completed_skeleton] = lengths[..] else {
        return Err("calibration rows missing".into());
    };
    Ok(Calibration {
        started_skeleton,
        completed_skeleton,
    })
}

struct Options {
    db: PathBuf,
    seed: u64,
    scale_div: u64,
    reads: usize,
    writes: usize,
}

fn options() -> Result<Options> {
    let (mut db, mut seed, mut scale_div, mut reads, mut writes) = (None, 1, 10, 5, 1);
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        let value = args.next().ok_or("missing option value")?;
        match argument.as_str() {
            "--db" => db = Some(PathBuf::from(value)),
            "--seed" => seed = value.parse()?,
            "--scale-div" => scale_div = value.parse()?,
            "--reads" => reads = value.parse()?,
            "--writes" => writes = value.parse()?,
            _ => return Err(format!("unknown option: {argument}").into()),
        }
    }
    Ok(Options {
        db: db.ok_or("--db PATH is required")?,
        seed,
        scale_div: scale_div.max(1),
        reads,
        writes: writes.max(1),
    })
}

/// Per-row CPU of the one-shot zstd level 3 compression and of the decompression of the stored
/// texts that this change newly tries to compress, as the minimum of several trials per row so
/// that a loaded machine does not show. This is the codec part of the writer and reader cost.
fn codec_report(texts: &[String]) -> Value {
    const TRIALS: usize = 9;
    let (mut compress, mut decompress, mut smaller) = (Vec::new(), Vec::new(), 0);
    for text in texts {
        let mut best_compress = u128::MAX;
        let mut frame = Vec::new();
        for _ in 0..TRIALS {
            let start = std::time::Instant::now();
            let packed = zstd::bulk::compress(text.as_bytes(), 3).unwrap_or_default();
            best_compress = best_compress.min(start.elapsed().as_nanos());
            frame = packed;
        }
        if frame.len() < text.len() {
            smaller += 1;
        }
        let mut best_decompress = u128::MAX;
        for _ in 0..TRIALS {
            let start = std::time::Instant::now();
            let plain = zstd::stream::decode_all(frame.as_slice()).unwrap_or_default();
            best_decompress = best_decompress.min(start.elapsed().as_nanos());
            assert_eq!(plain.len(), text.len());
        }
        compress.push(best_compress);
        decompress.push(best_decompress);
    }
    let summary = |values: &mut Vec<u128>| {
        values.sort_unstable();
        let n = values.len().max(1);
        json!({
            "median_ns": values.get(n / 2),
            "p90_ns": values.get(n * 9 / 10),
            "mean_ns": values.iter().sum::<u128>() / n as u128,
        })
    };
    json!({
        "report": "codec",
        "rows": texts.len(),
        "rows_smaller": smaller,
        "compress": summary(&mut compress),
        "decompress": summary(&mut decompress),
    })
}

/// CPU nanoseconds of the threads of this process whose name starts with `only` (all threads for
/// `""`), from the scheduler statistics.
fn cpu_ns(only: &str) -> Option<u64> {
    let mut total = 0;
    for task in std::fs::read_dir("/proc/self/task").ok()? {
        let path = task.ok()?.path();
        let name = std::fs::read_to_string(path.join("comm")).ok()?;
        if !name.trim_end().starts_with(only) {
            continue;
        }
        let text = std::fs::read_to_string(path.join("schedstat")).ok()?;
        total += text.split_whitespace().next()?.parse::<u64>().ok()?;
    }
    Some(total)
}

/// Writes the corpus through the real writer into the fresh database file `path` and returns the
/// CPU nanoseconds of the whole process and of the writer thread alone for the appends.
fn write_corpus(path: &Path, events: &[Event]) -> Result<(Option<u64>, Option<u64>)> {
    let config = StorageConfig {
        db_path: path.to_path_buf(),
        ..Default::default()
    };
    drop(Database::open(&config)?);
    let connection = Connection::open(&config.db_path)?;
    connection.execute(
        "INSERT INTO sessions (id, status, created_at_ns, updated_at_ns) VALUES ('m', 'running', 0, 0)",
        [],
    )?;
    connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(connection);

    let storage = Storage::open(config)?;
    let handle = storage.handle();
    handle.checkpoint_now()?;
    let (before, writer_before) = (cpu_ns(""), cpu_ns("storage-writer"));
    for event in events {
        handle.append_event(Some("m"), event)?;
    }
    handle.checkpoint_now()?;
    let process = cpu_ns("").zip(before).map(|(after, before)| after - before);
    let writer = cpu_ns("storage-writer")
        .zip(writer_before)
        .map(|(after, before)| after - before);
    drop(handle);
    drop(storage);
    Ok((process, writer))
}

/// The output database is created here and must not exist, with no `-wal`, `-shm` or `-journal`
/// beside it: an existing database is never opened, written or removed.
fn create_output(path: &Path) -> Result<()> {
    let name = path.file_name().ok_or("--db needs a file name")?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut sibling = name.to_os_string();
        sibling.push(suffix);
        if parent.join(&sibling).symlink_metadata().is_ok() {
            return Err(format!(
                "refusing to use {}: it already exists",
                parent.join(sibling).display()
            )
            .into());
        }
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    Ok(())
}

fn main() -> Result<()> {
    let options = options()?;
    create_output(&options.db)?;
    // The calibration database lives in a private temporary directory of this run.
    let calibration = {
        let scratch = tempfile::tempdir()?;
        calibrate(scratch.path())?
    };

    // The corpus: rows of all strata in one seeded interleaved order.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ options.seed);
    let mut plan: Vec<(usize, usize)> = Vec::new();
    for (index, stratum) in STRATA.iter().enumerate() {
        let rows = (stratum.window_rows / options.scale_div).max(1) as usize;
        plan.extend((0..rows).map(|n| (index, n)));
    }
    for i in (1..plan.len()).rev() {
        plan.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let mut events = Vec::with_capacity(plan.len());
    for (position, (index, n)) in plan.iter().enumerate() {
        let stratum = &STRATA[*index];
        let run = format!("run-{}", stratum.label);
        let call = format!("call-{index}-{n}");
        let stored = stratum.from + rng.below((stratum.to - stratum.from) as u64) as usize;
        events.push(Event {
            meta: meta(position as u64),
            kind: event_for(&mut rng, stratum, &run, &call, stored, &calibration),
        });
    }

    // The first write is the reported database; any further writes (`--writes`) only add CPU
    // samples of the same corpus and go to private temporary databases that are removed.
    let (write_cpu, first_writer_cpu) = write_corpus(&options.db, &events)?;
    let mut writer_cpu: Vec<Option<u64>> = vec![first_writer_cpu];
    if options.writes > 1 {
        let scratch = tempfile::tempdir()?;
        for repeat in 1..options.writes {
            let path = scratch.path().join(format!("repeat-{repeat}.db"));
            writer_cpu.push(write_corpus(&path, &events)?.1);
        }
    }

    let connection = Connection::open_with_flags(&options.db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Full reads through the deferred reader first, before any other read of the file: the first
    // one follows the writes only, the others are warm.
    let events_total: i64 =
        connection.query_row("SELECT count(*) FROM events", [], |row| row.get(0))?;
    let mut scans = Vec::new();
    for _ in 0..options.reads.max(1) {
        let before = cpu_ns("");
        let mut seen = 0u64;
        for_each_event_ordered_deferred(&connection, i64::MAX, |_| seen += 1)?;
        scans.push(cpu_ns("").zip(before).map(|(after, before)| after - before));
        assert_eq!(seen, events_total as u64);
    }
    println!(
        "{}",
        json!({ "report": "reads", "events": events_total, "scan_cpu_ns": scans })
    );

    let mut strata = connection.prepare(
        "SELECT run_id, subkind, body_format, typeof(payload), count(*), sum(octet_length(payload)), sum(blob_bytes)
         FROM events GROUP BY 1,2,3,4 ORDER BY 1,2,3,4",
    )?;
    let mut rows = strata.query([])?;
    while let Some(row) = rows.next()? {
        println!(
            "{}",
            json!({
                "report": "stratum",
                "run_id": row.get::<_, Option<String>>(0)?,
                "subkind": row.get::<_, Option<String>>(1)?,
                "body_format": row.get::<_, i64>(2)?,
                "type": row.get::<_, String>(3)?,
                "rows": row.get::<_, i64>(4)?,
                "payload_octets": row.get::<_, i64>(5)?,
                "blob_bytes": row.get::<_, i64>(6)?,
            })
        );
    }
    drop(rows);
    drop(strata);
    let counters: (i64, i64, i64, i64, i64) = connection.query_row(
        "SELECT (SELECT count(*) FROM events),
                (SELECT coalesce(sum(octet_length(payload)),0) FROM events),
                (SELECT count(*) FROM content_blobs),
                (SELECT coalesce(sum(length(data)),0) FROM content_blobs),
                (SELECT count(*) FROM content_blob_refs_event)",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    let accounted: i64 = connection.query_row(
        "SELECT coalesce(sum(blob_bytes),0) FROM events",
        [],
        |row| row.get(0),
    )?;
    let mut digest = Sha256::new();
    let mut decoded = 0u64;
    let mut tried: Vec<String> = Vec::new();
    for_each_event_ordered_deferred(&connection, i64::MAX, |row| {
        if let DeferredRow::Event(event) = row {
            let text = serde_json::to_string(&event.event.kind).unwrap_or_default();
            digest.update(event.id.to_le_bytes());
            digest.update(&text);
            decoded += 1;
            let tool = matches!(
                event.subkind.as_deref(),
                Some("ToolStarted" | "ToolCompleted")
            );
            if tool && (256..2048).contains(&text.len()) {
                tried.push(text);
            }
        }
    })?;
    println!("{}", codec_report(&tried));
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!(
        "{}",
        json!({
            "report": "totals",
            "seed": options.seed,
            "scale_div": options.scale_div,
            "events": counters.0,
            "payload_octets": counters.1,
            "content_blobs": counters.2,
            "content_blob_data_bytes": counters.3,
            "event_refs": counters.4,
            "event_blob_bytes_accounted": accounted,
            "decoded_events": decoded,
            "decoded_digest": hex,
            "process_cpu_ns": write_cpu,
            "writer_thread_cpu_ns": writer_cpu,
            "tried_rows": tried.len(),
            "skeleton_base": [calibration.started_skeleton, calibration.completed_skeleton],
        })
    );
    Ok(())
}
