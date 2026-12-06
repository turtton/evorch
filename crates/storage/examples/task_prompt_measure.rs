//! Net size of storing `Lifecycle/TaskPromptPublished` long strings as bodies, computed from
//! the rows of an existing database. Measurement only, not a CI test.
//!
//! The database is opened read-only through `Database::open_read_only` (no migration, no
//! write, no copy) and only aggregates are printed; no prompt text leaves the process.
//!
//! ```text
//! TP_DB=<path> TP_HOURS=36 \
//!   cargo run --release --offline -p storage --example task_prompt_measure
//! ```
//!
//! For every `TaskPromptPublished` row of the window it computes what the writer stores
//! today (the payload text) and what it would store after the change: the token container
//! (the payload with each string of at least 2,048 bytes, or starting with U+E000, replaced
//! by a 91-byte token) plus the body as a blob (zstd level 3, kept only when smaller), once
//! per distinct body. Bodies already in `content_blobs` are not looked up: the figure is the
//! cost when every body is new (the upper bound of the added blob bytes).

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use storage::Database;
use storage::inspect::{EventScope, InspectBodies, InspectEventsOptions};

const THRESHOLD: usize = 2_048;
const TOKEN_BYTES: usize = "\u{e000}evorch-body:v1:".len() + 64 + 1 + 6;

fn percentile(sorted: &[usize], p: f64) -> usize {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1;
    sorted[index]
}

fn needs_token(text: &str) -> bool {
    text.len() >= THRESHOLD || text.starts_with('\u{e000}')
}

fn blob_bytes(text: &str) -> usize {
    let compressed = zstd::encode_all(text.as_bytes(), 3).map_or(text.len(), |frame| frame.len());
    compressed.min(text.len())
}

fn hash_of(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn main() {
    let path = PathBuf::from(std::env::var("TP_DB").expect("TP_DB"));
    let hours: u64 = std::env::var("TP_HOURS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(36);
    let database = Database::open_read_only(&path).expect("open read-only");
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let slice_ns = 3_600_000_000_000_i64;
    let start_ns = now_ns - hours as i64 * slice_ns;

    let mut rows = 0_usize;
    let mut payload_total = 0_usize;
    let mut envelope_total = 0_usize;
    let mut tokenized_rows = 0_usize;
    let mut body_strings = 0_usize;
    let mut body_raw_total = 0_usize;
    let mut unique_raw_total = 0_usize;
    let mut unique_blob_total = 0_usize;
    let mut seen = HashSet::new();
    let mut payload_sizes = Vec::new();
    let mut body_sizes = Vec::new();
    let mut prompt_equals_user_text = 0_usize;
    let mut skipped_slices = 0_usize;

    let mut from = start_ns;
    while from < now_ns {
        let to = from + slice_ns;
        let (events, truncated) = database
            .inspect_events_with(
                EventScope::Window {
                    from_ns: from,
                    to_ns: to,
                },
                10_000,
                InspectEventsOptions {
                    bodies: InspectBodies::Resolved,
                    contains: Some("TaskPromptPublished"),
                },
            )
            .expect("read events");
        if truncated {
            skipped_slices += 1;
        }
        for event in events {
            if event.kind != "Lifecycle"
                || event.payload["payload"]["kind"] != "TaskPromptPublished"
            {
                continue;
            }
            rows += 1;
            let payload_text = serde_json::to_string(&event.payload).unwrap();
            payload_total += payload_text.len();
            payload_sizes.push(payload_text.len());
            let fields = &event.payload["payload"]["payload"];
            let (mut envelope, mut tokenized) = (payload_text.len(), false);
            let (prompt, user_text) = (fields["prompt"].as_str(), fields["user_text"].as_str());
            if prompt.is_some() && prompt == user_text {
                prompt_equals_user_text += 1;
            }
            for text in [prompt, user_text].into_iter().flatten() {
                if !needs_token(text) {
                    continue;
                }
                tokenized = true;
                // The string is JSON-escaped in the payload; the token is plain ASCII.
                let escaped = serde_json::to_string(text).unwrap().len();
                envelope = envelope - escaped + TOKEN_BYTES + 2;
                body_strings += 1;
                body_raw_total += text.len();
                body_sizes.push(text.len());
                if seen.insert(hash_of(text)) {
                    unique_raw_total += text.len();
                    unique_blob_total += blob_bytes(text);
                }
            }
            tokenized_rows += usize::from(tokenized);
            envelope_total += envelope;
        }
        from = to;
    }

    payload_sizes.sort_unstable();
    body_sizes.sort_unstable();
    let after = envelope_total + unique_blob_total;
    println!("window_hours={hours} truncated_slices={skipped_slices}");
    println!("rows={rows} tokenized_rows={tokenized_rows} body_strings={body_strings}");
    println!("prompt_equals_user_text_rows={prompt_equals_user_text}");
    println!(
        "payload_bytes_before={payload_total} payload_p50={} p90={} max={}",
        percentile(&payload_sizes, 0.5),
        percentile(&payload_sizes, 0.9),
        payload_sizes.last().copied().unwrap_or(0)
    );
    println!(
        "body_raw_bytes={body_raw_total} body_p50={} p90={} max={}",
        percentile(&body_sizes, 0.5),
        percentile(&body_sizes, 0.9),
        body_sizes.last().copied().unwrap_or(0)
    );
    println!(
        "unique_body_raw_bytes={unique_raw_total} unique_body_blob_bytes={unique_blob_total} \
         shared_body_strings={}",
        body_strings - seen.len()
    );
    println!("envelope_bytes_after={envelope_total}");
    println!(
        "total_after_all_new={after} net_saving_bytes={} net_saving_percent={:.1}",
        payload_total as i64 - after as i64,
        if payload_total == 0 {
            0.0
        } else {
            100.0 * (payload_total as f64 - after as f64) / payload_total as f64
        }
    );
}
