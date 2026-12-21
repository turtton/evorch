//! `evorch inspect` against a store written by the real storage writer and the
//! self-improvement collector, so a schema or evidence change that breaks the
//! diagnosis path fails here.

use std::path::{Path, PathBuf};
use std::process::Command;

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventMeta, LifecycleEvent, ToolEvent};
use runtime::escalation_review::{
    AttemptOutcome, AttemptRecord, Decision, Digest, MANIFEST_VERSION, ManifestKind, ManifestPart,
    ModelRequest, Outcome, OutcomeStatus, ReviewManifest, ReviewedContext, UserRequestRef,
    VerdictRecord,
};
use runtime::self_improvement::{ImprovementCollector, ImprovementPolicy, ImprovementSettings};
use serde_json::Value;
use storage::usage::{UsageRequestRecord, UsageStatus};
use storage::{RunContextRecord, Storage, StorageConfig};

fn inspect(db: &Path, args: &[&str]) -> Result<Value, String> {
    let output = Command::new(
        std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
    )
    .arg("inspect")
    .arg("--db")
    .arg(db)
    .args(args)
    .output()
    .unwrap();
    if output.status.success() {
        Ok(serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"].clone())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn context(run_id: &str, parent: Option<&str>, messages: &str) -> RunContextRecord {
    RunContextRecord {
        run_id: run_id.into(),
        role: "worker".into(),
        name: format!("{run_id}-name"),
        parent_run_id: parent.map(Into::into),
        config_json: "{}".into(),
        messages_json: messages.into(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Error".into(),
        restorable: false,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    }
}

/// A store holding one harness diagnostic for run-7, a child run-8 and an unrelated run-70.
fn fixture(dir: &Path) -> (PathBuf, Event) {
    let path = dir.join("evorch-events.db");
    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let handle = storage.handle();
    let diagnostic = DiagnosticEvent {
        source: "budget_tracker".into(),
        severity: DiagnosticSeverity::Warning,
        code: "NoProgress".into(),
        detail: "no progress across 5 turns".into(),
        run_id: Some("run-7".into()),
        thread_id: None,
        call_id: None,
    };
    let event = Event::new(diagnostic.clone());
    for event in [
        event.clone(),
        Event::new(LifecycleEvent::AgentRunStarted {
            run_id: "run-8".into(),
            parent_run_id: Some("run-7".into()),
            agent_name: "child".into(),
            role: "worker".into(),
        }),
        Event::new(DiagnosticEvent {
            run_id: Some("run-70".into()),
            ..diagnostic.clone()
        }),
    ] {
        handle.append_event(Some("evorch-gui"), &event).unwrap();
    }
    handle
        .upsert_run_context(&context(
            "run-7",
            None,
            r#"[{"role":"user","content":"go"},{"role":"assistant","content":"stuck"}]"#,
        ))
        .unwrap();
    handle
        .upsert_run_context(&context("run-8", Some("run-7"), "[]"))
        .unwrap();
    handle
        .append_run_ledger("run-7", r#"{"step":"tried"}"#)
        .unwrap();
    ImprovementCollector::new(ImprovementSettings {
        writer: handle,
        project: "p".into(),
        policy: ImprovementPolicy {
            draft_dir: Some(dir.join("drafts")),
            ..Default::default()
        },
    })
    .handle_diagnostic(&diagnostic);
    storage.close();
    (path, event)
}

#[test]
fn candidate_leads_back_to_its_run_and_events() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());

    let listed = inspect(&db, &["candidates", "--status", "new"]).unwrap();
    let candidates = listed["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["project"], "p");
    // Collector evidence is expanded from its stored JSON text.
    assert_eq!(candidates[0]["evidence"]["code"], "NoProgress");
    let id = candidates[0]["id"].as_str().unwrap();

    let candidate = inspect(&db, &["candidate", id]).unwrap();
    let observed = candidate["evidence"]["observed_at_ns"].as_u64().unwrap();
    let next: Vec<_> = candidate["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step.as_str().unwrap())
        .collect();
    assert_eq!(
        next,
        [
            "evorch inspect run run-7".to_owned(),
            "evorch inspect events --run run-7".to_owned(),
            format!("evorch inspect events --around {observed}"),
        ]
    );

    let run = inspect(&db, &["run", "run-7"]).unwrap();
    assert_eq!(run["context"]["messages_count"], 2);
    assert!(run["context"].get("messages_json").is_none());
    assert_eq!(run["children"][0]["run_id"], "run-8");
    assert_eq!(run["ledger"][0]["body"]["step"], "tried");
    // Only run-7's own events count: not the child's start event, not run-70.
    assert_eq!(run["event_kinds"], serde_json::json!({ "Diagnostic": 1 }));
    assert_eq!(
        run["diagnostics"][0]["payload"]["payload"]["code"],
        "NoProgress"
    );
    assert_eq!(run["improvement_candidates"][0]["candidate_id"], id);
    let full = inspect(&db, &["run", "run-7", "--full"]).unwrap();
    assert_eq!(full["context"]["messages_json"][1]["content"], "stuck");

    let events = inspect(&db, &["events", "--run", "run-7"]).unwrap();
    assert_eq!(events["events"].as_array().unwrap().len(), 1);
    assert_eq!(events["truncated_older"], false);
    // Direct intake stamps intake time; bus intake stamps the event's own wall clock.
    let around = inspect(&db, &["events", "--around", &observed.to_string()]).unwrap();
    assert!(
        around["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["payload"]["payload"]["run_id"] == "run-7")
    );
    let latest = inspect(
        &db,
        &["events", "--around", &observed.to_string(), "--limit", "1"],
    )
    .unwrap();
    assert_eq!(latest["events"].as_array().unwrap().len(), 1);
    assert_eq!(latest["truncated_older"], true);
}

#[test]
fn inspection_never_creates_or_migrates_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    assert!(
        inspect(&missing, &["candidates"])
            .unwrap_err()
            .contains("database not found")
    );
    assert!(!missing.exists());

    let (db, _) = fixture(dir.path());
    let connection = rusqlite::Connection::open(&db).unwrap();
    let current: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    connection
        .pragma_update(None, "user_version", current - 1)
        .unwrap();
    drop(connection);
    // The previous schema keeps a run's messages in one column: inspection refuses it
    // (and says how to convert it) instead of reading it, and changes nothing.
    let error = inspect(&db, &["candidates"]).unwrap_err();
    assert!(error.contains("conversion command"), "{error}");
    let version: u32 = rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, current - 1);
}

#[test]
fn storage_reports_sizes_without_conversation_text_or_writes() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    let before = std::fs::read(&db).unwrap();

    let logical = inspect(&db, &["storage"]).unwrap();
    assert_eq!(logical["run_contexts"]["rows"], 2);
    assert!(logical["events"]["rows"].as_i64().unwrap() >= 3);
    assert_eq!(logical["files"]["db_bytes"], before.len());
    assert!(logical.get("physical").is_none());
    assert!(logical["top_threads"].as_array().unwrap().len() <= 10);

    let physical = inspect(&db, &["storage", "--physical", "--top", "1"]).unwrap();
    assert_eq!(physical["physical"]["auto_vacuum"]["mode"], "incremental");
    assert!(physical["physical"]["page_size"].as_i64().unwrap() > 0);
    assert!(
        physical["physical"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|table| table["table"] == "events")
    );

    // run-7's snapshot holds "stuck"; sizes may be reported, text never.
    for output in [&logical, &physical] {
        assert!(!output.to_string().contains("stuck"));
    }
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn inspecting_a_live_wal_reads_its_data_and_leaves_the_database_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    let before = std::fs::read(&db).unwrap();
    let baseline = inspect(&db, &["storage"]).unwrap()["events"]["rows"]
        .as_i64()
        .unwrap();

    // A writer in this process keeps committed data in the WAL, unmerged, while the CLI
    // reads from its own process.
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute(
            "INSERT INTO events(session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload)
             VALUES ('s', 1, 0, 0, 'Raw', '{}')",
            [],
        )
        .unwrap();

    let live = inspect(&db, &["storage", "--physical"]).unwrap();
    // Read before the writer closes: its own close would merge the WAL.
    let after = std::fs::read(&db).unwrap();
    drop(writer);

    assert_eq!(live["events"]["rows"], baseline + 1);
    assert!(live["files"]["wal_bytes"].as_u64().unwrap() > 0);
    assert!(after == before, "inspection changed the database file");
}

#[test]
fn inspection_refused_by_the_lease_prints_an_error_and_no_json() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    let mut lease = db.as_os_str().to_owned();
    lease.push(".maintenance-lock");
    let maintenance = std::fs::OpenOptions::new().write(true).open(lease).unwrap();
    maintenance.try_lock().unwrap();

    let output = Command::new(
        std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
    )
    .arg("inspect")
    .arg("--db")
    .arg(&db)
    .arg("storage")
    .output()
    .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("offline maintenance"), "{error}");
    drop(maintenance);
    assert!(inspect(&db, &["storage"]).is_ok());
}

/// Every file under `dir` with its bytes, directories included (recursively). SQLite's own
/// reader protocol may create the database's `-wal` and `-shm` files (see
/// `storage::inspect::open`), so exactly those are left out; any other file, and every byte
/// of the rest, must stay as it was.
fn directory_state(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            if path.is_dir() {
                out.push((format!("{name}/"), Vec::new()));
                walk(root, &path, out);
            } else if !(name == "evorch-events.db-wal" || name == "evorch-events.db-shm") {
                out.push((name, std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

// Given: a database without a lease file (a copy of the database alone) / When: it is
// inspected / Then: it is refused with the way out and nothing is created next to it;
// once the empty lease file exists the same inspection works.
#[test]
fn inspecting_a_database_without_a_lease_file_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    let mut lease = db.as_os_str().to_owned();
    lease.push(".maintenance-lock");
    std::fs::remove_file(&lease).unwrap();
    let before = directory_state(dir.path());

    for args in [&["storage"][..], &["candidates"]] {
        let error = inspect(&db, args).unwrap_err();
        assert!(error.contains("maintenance lease file"), "{error}");
        assert!(directory_state(dir.path()) == before, "{args:?}");
        assert!(!Path::new(&lease).exists(), "{args:?} created the lease");
        assert!(!dir.path().join("evorch-events.db-wal").exists());
        assert!(!dir.path().join("evorch-events.db-shm").exists());
    }

    std::fs::File::create(&lease).unwrap();
    assert!(inspect(&db, &["storage"]).is_ok());
}

// Given: a core holding the database lease shared, as the host does for its whole life /
// When: every kind of inspection runs / Then: it is not refused (an inspection neither
// keeps a core from starting nor is kept out by one) and it changes and adds no file.
#[test]
fn inspection_next_to_a_live_core_changes_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    let root = dir.path().join("ownership");
    let core = storage::shared_with_wait(&db, &root, std::time::Duration::ZERO).unwrap();
    let before = directory_state(dir.path());

    for args in [
        &["candidates"][..],
        &["run", "run-7", "--full"],
        &["events", "--run", "run-7"],
        &["storage", "--physical"],
        &["stats", "tools"],
        &["stats", "requests"],
        &["stats", "events", "--role", "worker", "--model", "m"],
        &["check-bodies", "--verify"],
    ] {
        inspect(&db, args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
        let after = directory_state(dir.path());
        let names = |state: &[(String, Vec<u8>)]| {
            state
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&after), names(&before), "{args:?} added a file");
        for ((name, was), (_, now)) in before.iter().zip(&after) {
            assert!(was == now, "{args:?} changed {name}");
        }
    }
    drop(core);
}

// Given: offline maintenance holding the lease / When: inspecting through a symlink to
// the database or to its directory / Then: refused like the direct path (the lease is
// named after the canonical path), and it is available again once maintenance ends.
#[test]
fn inspection_through_an_alias_is_refused_while_maintenance_holds_the_lease() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    let maintenance = storage::try_exclusive(&db, &dir.path().join("ownership"))
        .unwrap()
        .unwrap();
    let aliases = tempfile::tempdir().unwrap();
    let file_link = aliases.path().join("file.db");
    test_support::files::symlink_file(&db, &file_link).unwrap();
    let dir_link = aliases.path().join("dir");
    test_support::files::symlink_dir(dir.path(), &dir_link).unwrap();

    for alias in [file_link, dir_link.join("evorch-events.db")] {
        let error = inspect(&alias, &["storage"]).unwrap_err();
        assert!(error.contains("offline maintenance"), "{error}");
    }
    drop(maintenance);
    assert!(inspect(&db, &["storage"]).is_ok());
}

#[test]
fn malformed_arguments_print_usage() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(dir.path());
    for args in [
        &["events"][..],
        &["events", "--run", "run-7", "--around", "1"],
        &["candidate"],
        &["candidates", "--status", "open"],
        &["run", "run-7", "--bogus", "x"],
        &["storage", "--top", "0"],
        &["storage", "--top"],
        &["storage", "--full"],
        &["candidates", "--physical"],
        &["blob"],
        &["blob", "abcdef123456", "--verify"],
        &["blob", "abcdef123456", "--ref-limit", "0"],
        &["blob", "abcdef123456", "--ref-offset", "x"],
        &["storage", "--content"],
        &["check-bodies", "--run", "a", "--thread", "b"],
        &["stats"],
        &["stats", "everything"],
        &["stats", "tools", "--since", "x"],
        &["stats", "tools", "--format", "csv"],
        &["stats", "tools", "--limit", "3"],
        &["check-bodies", "--content"],
    ] {
        assert!(
            inspect(&db, args)
                .unwrap_err()
                .contains("usage: evorch inspect"),
            "{args:?}"
        );
    }
}

fn attempt(request_id: &str, model: &str) -> AttemptRecord {
    AttemptRecord {
        request_id: request_id.into(),
        provider: "p".into(),
        profile: None,
        protocol: "openai-chat-completions".into(),
        model: model.into(),
        streaming: false,
        outcome: AttemptOutcome::Completed {
            finish_reason: "stop".into(),
        },
    }
}

fn request_ref(id: &str) -> UserRequestRef {
    UserRequestRef {
        evidence_id: Some(id.into()),
        kind: Some("host_chat".into()),
        target_run_id: "run-7".into(),
        answers_question_id: None,
    }
}

fn review_manifest(run_id: &str) -> ReviewManifest {
    ReviewManifest {
        version: MANIFEST_VERSION,
        review_id: Some(format!("review-of-{run_id}")),
        kind: ManifestKind::Shell,
        scope: "network_only".into(),
        tool: Some("shell".into()),
        run_id: run_id.into(),
        model_request: Some(ModelRequest {
            category: "tool_execution".into(),
            role: "Reviewer".into(),
            requested_at_ns: 1_000,
            finished_at_ns: Some(2_000),
        }),
        instruction: Some(Digest {
            sha256: "1".repeat(64),
            bytes: 10,
        }),
        schema: None,
        payload: Some(Digest {
            sha256: "2".repeat(64),
            bytes: 20,
        }),
        attempts: vec![
            attempt("req-kept", "reviewer-model"),
            attempt("req-expired", "fallback-model"),
        ],
        context: Some(ReviewedContext {
            root_run_id: run_id.into(),
            lineage_run_ids: vec![run_id.into()],
            delegation_chain: Vec::new(),
            evidence_revision: 3,
            user_request_count: 3,
            user_requests: vec![request_ref("ev-1"), request_ref("ev-2")],
            user_request_parts: 1,
            project_rules: None,
            loaded_skills: Vec::new(),
            harness_facts: None,
            run_verification: None,
            lane_brief: Some(runtime::escalation_review::LaneBriefRecord {
                brief_revision: 4,
                sent: Digest {
                    sha256: "4".repeat(64),
                    bytes: 42,
                },
            }),
            lead_thread: None,
            lead_evidence_unavailable: false,
        }),
        outcome: Outcome {
            status: OutcomeStatus::Decided,
            verdict: Some(VerdictRecord {
                approve: false,
                risk_level: runtime::escalation_review::RiskLevel::Medium,
                scope_match: runtime::escalation_review::ScopeMatch::Partial,
                reason: Digest {
                    sha256: "f".repeat(64),
                    bytes: 16,
                },
                decision: Decision::Deny,
            }),
        },
    }
}

fn usage_request(request_id: &str, run_id: &str, at_ns: i64, purpose: &str) -> UsageRequestRecord {
    UsageRequestRecord {
        context_tokens: None,
        usage_reported: true,
        request_id: request_id.into(),
        at_ns,
        provider: "p".into(),
        profile: None,
        model: "reviewer-model".into(),
        run_id: Some(run_id.into()),
        parent_run_id: None,
        role: None,
        purpose: Some(purpose.into()),
        status: UsageStatus::Ok,
        failure: None,
        finish_reason: None,
        input_tokens: 1,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        ttft_ms: None,
        duration_ms: 1,
        cost_usd: None,
        service_tier: None,
    }
}

#[test]
fn run_shows_each_review_manifest_with_its_attempts_and_complete_user_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evorch-events.db");
    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let handle = storage.handle();
    let manifest = review_manifest("run-7");
    let part = ManifestPart {
        review_id: "review-of-run-7".into(),
        index: 0,
        count: 1,
        user_requests: vec![request_ref("ev-3")],
    };
    let emit = |run: &str, detail: String, severity| {
        Event::new(DiagnosticEvent {
            source: "sandbox".into(),
            severity,
            code: "escalation_review_manifest".into(),
            detail,
            run_id: Some(run.into()),
            thread_id: Some("thread-1".into()),
            call_id: Some("call-1".into()),
        })
    };
    for event in [
        emit(
            "run-7",
            serde_json::to_string(&manifest).unwrap(),
            DiagnosticSeverity::Info,
        ),
        emit(
            "run-7",
            serde_json::json!({ "manifest_part": part }).to_string(),
            DiagnosticSeverity::Info,
        ),
        emit(
            "run-7",
            format!(
                "manifest could not be recorded: boom; payload_sha256={}",
                "3".repeat(64)
            ),
            DiagnosticSeverity::Warning,
        ),
        emit(
            "run-70",
            serde_json::to_string(&review_manifest("run-70")).unwrap(),
            DiagnosticSeverity::Info,
        ),
    ] {
        handle.append_event(Some("evorch-gui"), &event).unwrap();
    }
    // Only one of the two attempts is still in the ledger.
    handle
        .record_usage_requests(vec![
            usage_request("req-kept", "run-7", 1_500, "escalation_review"),
            usage_request("req-unrelated", "run-7", 1_500, "escalation_review"),
        ])
        .unwrap();
    storage.close();

    let run = inspect(&path, &["run", "run-7"]).unwrap();
    let manifests = run["review_manifests"].as_array().unwrap();
    assert_eq!(manifests.len(), 2, "the continuation is joined, not listed");
    assert_eq!(run["diagnostics"].as_array().unwrap().len(), 0);

    let first = &manifests[0];
    assert_eq!(first["call_id"], "call-1");
    assert_eq!(first["thread_id"], "thread-1");
    assert_eq!(first["manifest"]["payload"]["sha256"], "2".repeat(64));
    assert_eq!(first["manifest"]["outcome"]["verdict"]["decision"], "deny");
    assert_eq!(
        first["manifest"]["context"]["lane_brief"]["brief_revision"],
        4
    );
    assert_eq!(
        first["manifest"]["context"]["lane_brief"]["sent"]["sha256"],
        "4".repeat(64)
    );
    let ids: Vec<_> = first["manifest"]["context"]["user_requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|request| request["evidence_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["ev-1", "ev-2", "ev-3"]);
    assert_eq!(first["user_requests_complete"], true);
    // The manifest names both attempts and their models by itself.
    let attempts = first["manifest"]["attempts"].as_array().unwrap();
    assert_eq!(attempts[1]["request_id"], "req-expired");
    assert_eq!(attempts[1]["model"], "fallback-model");
    let ledger = first["usage_requests"].as_array().unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0]["request_id"], "req-kept");

    let unreadable = &manifests[1];
    assert_eq!(unreadable["severity"], "warning");
    assert!(unreadable["manifest"].is_null());
    assert!(
        unreadable["detail"]
            .as_str()
            .unwrap()
            .contains("could not be recorded")
    );
    assert_eq!(unreadable["usage_requests"], serde_json::json!([]));
}

/// `user_requests_complete` for a manifest of three inputs (two inline, one
/// expected continuation) followed by the given continuation events.
fn completeness_with(parts: &[ManifestPart]) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evorch-events.db");
    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let handle = storage.handle();
    let emit = |detail: String| {
        Event::new(DiagnosticEvent {
            source: "sandbox".into(),
            severity: DiagnosticSeverity::Info,
            code: "escalation_review_manifest".into(),
            detail,
            run_id: Some("run-9".into()),
            thread_id: None,
            call_id: Some("call-1".into()),
        })
    };
    handle
        .append_event(
            Some("evorch-gui"),
            &emit(serde_json::to_string(&review_manifest("run-9")).unwrap()),
        )
        .unwrap();
    for part in parts {
        handle
            .append_event(
                Some("evorch-gui"),
                &emit(serde_json::json!({ "manifest_part": part }).to_string()),
            )
            .unwrap();
    }
    storage.close();
    let run = inspect(&path, &["run", "run-9"]).unwrap();
    let manifests = run["review_manifests"].as_array().unwrap();
    assert_eq!(manifests.len(), 1);
    manifests[0]["user_requests_complete"].clone()
}

#[test]
fn a_split_user_request_list_is_complete_only_when_every_part_is_there_exactly_once() {
    let part = |index: usize, count: usize| ManifestPart {
        review_id: "review-of-run-9".into(),
        index,
        count,
        user_requests: vec![request_ref(&format!("ev-part-{index}"))],
    };
    assert_eq!(completeness_with(&[part(0, 1)]), true);
    assert_eq!(completeness_with(&[]), false, "missing part");
    assert_eq!(
        completeness_with(&[part(0, 1), part(0, 1)]),
        false,
        "repeated index"
    );
    assert_eq!(completeness_with(&[part(0, 2)]), false, "count disagrees");
    assert_eq!(completeness_with(&[part(1, 1)]), false, "gap at index 0");
    let stranger = ManifestPart {
        review_id: "another-review".into(),
        ..part(0, 1)
    };
    assert_eq!(
        completeness_with(&[stranger]),
        false,
        "part of another review"
    );
}

/// A review's manifest and its continuation part are written together, so the
/// retention that removes an expired manifest removes its parts too, and the
/// remaining reviews still join theirs.
#[test]
fn expired_review_manifests_leave_with_their_parts_and_inspect_still_joins_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evorch-events.db");
    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let handle = storage.handle();
    let day = std::time::Duration::from_secs(86_400);
    let emit = |run: &str, code: &str, detail: String, age_days: u32| {
        let mut event = Event::new(DiagnosticEvent {
            source: "sandbox".into(),
            severity: DiagnosticSeverity::Info,
            code: code.into(),
            detail,
            run_id: Some(run.into()),
            thread_id: None,
            call_id: None,
        });
        event.meta.wall_clock -= day * age_days;
        event
    };
    // Between the 30 days of ordinary diagnostics and the 90 of audit records.
    let kept_age = 60;
    let expired_age = 100;
    for (run, age) in [("run-old", expired_age), ("run-kept", kept_age)] {
        handle
            .upsert_run_context(&context(run, None, "[]"))
            .unwrap();
        let part = ManifestPart {
            review_id: format!("review-of-{run}"),
            index: 0,
            count: 1,
            user_requests: vec![request_ref("ev-3")],
        };
        for detail in [
            serde_json::to_string(&review_manifest(run)).unwrap(),
            serde_json::json!({ "manifest_part": part }).to_string(),
        ] {
            handle
                .append_event(
                    Some("evorch-gui"),
                    &emit(run, "escalation_review_manifest", detail, age),
                )
                .unwrap();
        }
        handle
            .append_event(
                Some("evorch-gui"),
                &emit(run, "ordinary", "note".into(), kept_age),
            )
            .unwrap();
    }
    handle.checkpoint_now().unwrap();
    storage.close();

    let expired = inspect(&path, &["run", "run-old"]).unwrap();
    assert_eq!(expired["review_manifests"], serde_json::json!([]));
    let kept = inspect(&path, &["run", "run-kept"]).unwrap();
    let manifests = kept["review_manifests"].as_array().unwrap();
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0]["user_requests_complete"], true);
    assert_eq!(kept["diagnostics"].as_array().unwrap().len(), 0);
}

/// SHA-256 of "hello": the hash a blob of that text must carry.
const HELLO_HASH: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

fn blob_store(dir: &Path) -> (PathBuf, rusqlite::Connection) {
    let (db, _) = fixture(dir);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO content_blobs(hash, byte_len, codec, data) VALUES (unhex(?1), 5, 0, 'hello')",
        [HELLO_HASH],
    )
    .unwrap();
    (db, conn)
}

/// Runs `evorch inspect` and returns its exit code with the document it printed.
fn inspect_status(db: &Path, args: &[&str]) -> (i32, Value) {
    let output = Command::new(
        std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
    )
    .arg("inspect")
    .arg("--db")
    .arg(db)
    .args(args)
    .output()
    .unwrap();
    let document = serde_json::from_slice::<Value>(&output.stdout).unwrap_or(Value::Null);
    (output.status.code().unwrap(), document["result"].clone())
}

#[test]
fn blob_shows_a_body_by_hash_prefix_and_what_waits_for_collection() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = blob_store(dir.path());
    conn.execute(
        "INSERT INTO content_blob_gc_queue SELECT id FROM content_blobs",
        [],
    )
    .unwrap();

    let (code, blob) = inspect_status(&db, &["blob", &HELLO_HASH[..12]]);

    assert_eq!(code, 0);
    assert_eq!(blob["hash"], HELLO_HASH);
    assert_eq!(blob["byte_len"], 5);
    assert_eq!(blob["codec"], "plain");
    assert_eq!(blob["content"]["text"], "hello");
    assert_eq!(blob["waiting_for_collection"], true);
    assert_eq!(blob["referenced_by"], serde_json::json!([]));

    // A prefix that is too short, or names nothing, is an error with no document.
    for prefix in ["2cf24d", "000000000000"] {
        let (code, document) = inspect_status(&db, &["blob", prefix]);
        assert_eq!((code, document), (1, Value::Null), "{prefix}");
    }
}

#[test]
fn check_bodies_exits_nonzero_exactly_when_it_finds_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = blob_store(dir.path());

    // A blob nothing refers to and nothing will collect is an orphan.
    let (code, report) = inspect_status(&db, &["check-bodies"]);
    assert_eq!(code, 1);
    assert_eq!(report["ok"], false);
    assert_eq!(report["problems"][0]["kind"], "orphan_blob");
    assert_eq!(report["problems"][0]["hash"], HELLO_HASH);

    // Queued for collection it is merely waiting, and verification passes.
    conn.execute(
        "INSERT INTO content_blob_gc_queue SELECT id FROM content_blobs",
        [],
    )
    .unwrap();
    let (code, report) = inspect_status(&db, &["check-bodies", "--verify"]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["ok"], true);
    assert_eq!(report["waiting_for_collection"], 1);
    assert_eq!(report["verified"], true);

    // Bytes that no longer match the hash are found by verification only.
    conn.execute("UPDATE content_blobs SET data = 'hellp'", [])
        .unwrap();
    assert_eq!(inspect_status(&db, &["check-bodies"]).0, 0);
    let (code, report) = inspect_status(&db, &["check-bodies", "--verify"]);
    assert_eq!(code, 1);
    assert_eq!(report["problems"][0]["kind"], "blob_unreadable");

    // A scope without owners to look at has nothing to report.
    assert_eq!(
        inspect_status(&db, &["check-bodies", "--run", "run-7"]).0,
        0
    );
}

#[test]
fn storage_reports_the_bodies_section() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _conn) = blob_store(dir.path());
    let storage = inspect(&db, &["storage"]).unwrap();
    assert_eq!(storage["bodies"]["blobs"], 1);
    assert_eq!(storage["bodies"]["plain_bytes"], 5);
    assert_eq!(storage["bodies"]["by_codec"][0]["codec"], "plain");
    assert_eq!(storage["bodies"]["unreferenced"]["unregistered_orphans"], 1);
}

fn phase_change(
    run: &str,
    to: event_bus::AgentRunPhase,
    waiting: Option<event_bus::WaitingCause>,
) -> Event {
    Event::new(LifecycleEvent::AgentRunStateChanged {
        run_id: run.into(),
        from: event_bus::AgentRunPhase::Running,
        to,
        reason: None,
        waiting,
    })
}

#[test]
fn run_shows_the_recorded_waiting_cause_in_every_view_and_drops_it_when_the_run_resumes() {
    use event_bus::{AgentRunPhase, WaitingCause};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evorch-events.db");
    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let handle = storage.handle();
    let waiting = phase_change(
        "run-7",
        AgentRunPhase::Waiting,
        Some(WaitingCause::TurnCompleted),
    );
    handle.append_event(Some("evorch-gui"), &waiting).unwrap();
    handle
        .upsert_run_context(&context(
            "run-7",
            None,
            r#"[{"role":"user","content":"go"}]"#,
        ))
        .unwrap();
    storage.close();

    for args in [
        vec!["run", "run-7"],
        vec!["run", "run-7", "--full"],
        vec!["run", "run-7", "--messages", "0..1"],
    ] {
        let recorded = &inspect(&path, &args).unwrap()["recorded_state"];
        assert_eq!(recorded["phase"], "Waiting", "{args:?}");
        assert!(recorded["reason"].is_null(), "{args:?}");
        assert_eq!(
            recorded["waiting"],
            serde_json::to_value(WaitingCause::TurnCompleted).unwrap(),
            "{args:?}"
        );
        // The wait began when its event was recorded.
        assert_eq!(
            recorded["recorded_at_ns"],
            inspect(&path, &["events", "--run", "run-7"]).unwrap()["events"][0]["wall_clock_ns"],
            "{args:?}"
        );
    }

    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    storage
        .handle()
        .append_event(
            Some("evorch-gui"),
            &phase_change("run-7", AgentRunPhase::Running, None),
        )
        .unwrap();
    storage.close();
    let recorded = &inspect(&path, &["run", "run-7"]).unwrap()["recorded_state"];
    assert_eq!(recorded["phase"], "Running");
    assert!(recorded["waiting"].is_null());
}

// ---- `inspect stats` ------------------------------------------------------------------

const T0: u64 = 1_700_000_000_000_000_000;

fn event_at(kind: ToolEvent, at_ns: u64) -> Event {
    Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: std::time::Duration::from_nanos(at_ns),
            wall_clock: std::time::UNIX_EPOCH + std::time::Duration::from_nanos(at_ns),
        },
        kind: kind.into(),
    }
}

fn tool_started(tool: &str, run: &str, input: Value, at_ns: u64) -> Event {
    event_at(
        ToolEvent::ToolStarted {
            tool_name: tool.into(),
            call_id: format!("call-{at_ns}"),
            input: Some(input),
            run_id: Some(run.into()),
            parent_call_id: None,
        },
        at_ns,
    )
}

fn role_context(run_id: &str, role: &str, parent: Option<&str>) -> RunContextRecord {
    RunContextRecord {
        role: role.into(),
        ..context(run_id, parent, "[]")
    }
}

fn open_store(db: &Path) -> Storage {
    Storage::open(StorageConfig {
        db_path: db.to_path_buf(),
        ..Default::default()
    })
    .unwrap()
}

/// stdout and the exit status of an inspection, as printed.
fn inspect_text(db: &Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(
        std::env::var("CARGO_BIN_EXE_evorch-offline").expect("CARGO_BIN_EXE_evorch-offline"),
    )
    .arg("inspect")
    .arg("--db")
    .arg(db)
    .args(args)
    .output()
    .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn window_args(axis: &'static str, since: u64, until: u64) -> Vec<String> {
    vec![
        "stats".into(),
        axis.into(),
        "--since".into(),
        since.to_string(),
        "--until".into(),
        until.to_string(),
    ]
}

fn stats(db: &Path, axis: &'static str, since: u64, until: u64, extra: &[&str]) -> Value {
    let mut args = window_args(axis, since, until);
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    inspect(db, &args).unwrap_or_else(|error| panic!("{args:?}: {error}"))
}

fn tool_rows(result: &Value) -> Vec<(String, String, String, u64, u64)> {
    result["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["role"].as_str().unwrap().to_owned(),
                row["scope"].as_str().unwrap().to_owned(),
                row["tool"].as_str().unwrap().to_owned(),
                row["calls"].as_u64().unwrap(),
                row["runs"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn started_events(result: &Value) -> u64 {
    result["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "Tool" && row["subkind"] == "ToolStarted")
        .map_or(0, |row| row["count"].as_u64().unwrap())
}

/// A store written by the real writer with three shell starts of two root runs in the three
/// stored forms (TEXT, an inline zstd BLOB, a tokenized body), a fourth start that is both
/// tokenized and a BLOB, a child run's start and a completion.
fn stats_store(dir: &Path) -> PathBuf {
    let db = dir.join("evorch-events.db");
    let storage = open_store(&db);
    let handle = storage.handle();
    for record in [
        role_context("root-a", "worker", None),
        role_context("root-b", "Worker", None),
        role_context("child-a", "worker", Some("root-a")),
    ] {
        handle.upsert_run_context(&record).unwrap();
    }
    // Every string stays below the 2,048-byte token threshold, the whole input does not.
    let lines: Vec<String> = (0..10)
        .map(|index| {
            format!("line {index} of a compressible input\n").repeat(80)[..1_900].to_owned()
        })
        .collect();
    let events = [
        tool_started(
            "shell",
            "root-a",
            serde_json::json!({ "cmd": "ls LEAK-INPUT-MARKER" }),
            T0 + 1,
        ),
        tool_started("shell", "root-a", serde_json::json!(lines), T0 + 2),
        tool_started(
            "shell",
            "root-b",
            serde_json::json!({ "script": "y".repeat(5_000) }),
            T0 + 3,
        ),
        tool_started(
            "apply_patch",
            "root-b",
            serde_json::json!({ "big": "z".repeat(5_000), "lines": lines }),
            T0 + 4,
        ),
        tool_started(
            "shell",
            "child-a",
            serde_json::json!({ "cmd": "pwd" }),
            T0 + 5,
        ),
        event_at(
            ToolEvent::ToolCompleted {
                tool_name: "shell".into(),
                call_id: format!("call-{}", T0 + 1),
                is_error: false,
                output: Some("LEAK-OUTPUT-MARKER".into()),
                detail: None,
                run_id: Some("root-a".into()),
                parent_call_id: None,
            },
            T0 + 6,
        ),
    ];
    for event in &events {
        handle.append_event(Some("evorch-gui"), event).unwrap();
    }
    storage.close();
    db
}

// Given: tool starts stored as TEXT, as an inline zstd BLOB and with a tokenized body /
// When: the tools axis is read through the CLI / Then: all three are counted, 3 calls from
// 2 runs, the child run is separate, and completions are not calls.
#[test]
fn stats_tools_counts_text_compressed_and_tokenized_starts() {
    let dir = tempfile::tempdir().unwrap();
    let db = stats_store(dir.path());

    // The fixture is what the scenario needs: look at the stored forms first.
    let connection = rusqlite::Connection::open(&db).unwrap();
    let forms: Vec<(String, String, i64, i64)> = connection
        .prepare(
            "SELECT typeof(payload), hex(substr(payload, 1, 4)), body_format, \
             (SELECT COUNT(*) FROM content_blob_refs_event r WHERE r.event_id = events.id) \
             FROM events WHERE kind = 'Tool' AND subkind = 'ToolStarted' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(forms[0].0, "text");
    assert_eq!(
        (forms[1].0.as_str(), forms[1].1.as_str(), forms[1].2),
        ("blob", "28B52FFD", 0)
    );
    assert_eq!(forms[2].0, "text");
    assert_eq!((forms[2].2, forms[2].3 > 0), (1, true));
    assert_eq!(
        (forms[3].0.as_str(), forms[3].1.as_str(), forms[3].2),
        ("blob", "28B52FFD", 1)
    );
    assert!(forms[3].3 > 0);
    drop(connection);

    let tools = stats(&db, "tools", T0, T0 + 100, &[]);
    assert_eq!(tools["axis"], "tools");
    assert_eq!(
        tool_rows(&tools),
        [
            ("worker", "root", "shell", 3, 2),
            ("worker", "child", "shell", 1, 1),
            ("worker", "root", "apply_patch", 1, 1),
            ("(total)", "", "", 5, 3),
        ]
        .map(|(a, b, c, d, e)| (a.to_owned(), b.to_owned(), c.to_owned(), d, e))
    );
    let only_root = stats(
        &db,
        "tools",
        T0,
        T0 + 100,
        &["--role", "worker", "--project", "none"],
    );
    assert_eq!(tool_rows(&only_root).len(), 1);

    let events = stats(&db, "events", T0, T0 + 100, &[]);
    assert_eq!(started_events(&events), 5);
    assert!(events["rows"].as_array().unwrap().iter().any(|row| {
        row["kind"] == "Tool" && row["subkind"] == "ToolCompleted" && row["count"] == 1
    }));

    // Nothing of the inputs or outputs is printed, in either format.
    let (ok, table, _) = inspect_text(
        &db,
        &[
            "stats",
            "tools",
            "--since",
            &T0.to_string(),
            "--until",
            &(T0 + 100).to_string(),
            "--format",
            "table",
        ],
    );
    assert!(ok);
    let table_rows: Vec<Vec<&str>> = table
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert!(
        table_rows.contains(&vec!["role", "scope", "tool", "calls", "runs"]),
        "{table}"
    );
    assert!(
        table_rows.contains(&vec!["worker", "root", "shell", "3", "2"]),
        "{table}"
    );
    for text in [table, tools.to_string(), events.to_string()] {
        assert!(
            !text.contains("LEAK-") && !text.contains("zzzz") && !text.contains("yyyy"),
            "{text}"
        );
    }
}

// Given: two real tool starts rewritten in the fixture to rows the backfill has not converted
// (subkind NULL) and rows it marked (empty subkind, not a diagnostic), both without a run
// column / When: each axis reads windows around them / Then: each is one call and one event
// by itself, two together, and `--role` follows the run the payload names.
#[test]
fn stats_restores_unconverted_rows_from_their_payload_once() {
    // SystemTime uses 100 ns ticks on Windows. Use representable instants
    // while preserving the single-nanosecond SQL query windows.
    const FIRST: u64 = T0 + 100;
    const SECOND: u64 = FIRST + 100;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("evorch-events.db");
    let storage = open_store(&db);
    let handle = storage.handle();
    handle
        .upsert_run_context(&role_context("root-w", "worker", None))
        .unwrap();
    handle
        .upsert_run_context(&role_context("root-r", "reviewer", None))
        .unwrap();
    for event in [
        tool_started("shell", "root-w", serde_json::json!({}), FIRST),
        tool_started("shell", "root-r", serde_json::json!({}), SECOND),
    ] {
        handle.append_event(Some("evorch-gui"), &event).unwrap();
    }
    storage.close();
    let connection = rusqlite::Connection::open(&db).unwrap();
    for (subkind, at) in [("NULL", FIRST), ("''", SECOND)] {
        let changed = connection
            .execute(
                &format!(
                    "UPDATE events SET subkind = {subkind}, run_id = NULL WHERE wall_clock_ns = ?1"
                ),
                [i64::try_from(at).unwrap()],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
    drop(connection);

    let counts = |since: u64, until: u64, extra: &[&str]| {
        (
            tool_rows(&stats(&db, "tools", since, until, extra))
                .last()
                .map(|total| total.3)
                .unwrap(),
            started_events(&stats(&db, "events", since, until, extra)),
        )
    };
    assert_eq!(counts(FIRST, FIRST + 1, &[]), (1, 1));
    assert_eq!(counts(SECOND, SECOND + 1, &[]), (1, 1));
    assert_eq!(counts(T0, SECOND + 1, &[]), (2, 2));
    assert_eq!(counts(T0, SECOND + 1, &["--role", "worker"]), (1, 1));
    assert_eq!(counts(T0, SECOND + 1, &["--role", "REVIEWER"]), (1, 1));
    assert_eq!(counts(T0, SECOND + 1, &["--role", "explorer"]), (0, 0));
}

#[test]
fn stats_requests_reports_provider_metrics_for_the_window_and_model() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("evorch-events.db");
    let storage = open_store(&db);
    let at = |offset: u64| i64::try_from(T0 + offset).unwrap();
    let mut slow = usage_request("slow", "run-1", at(1), "agent_turn");
    slow.output_tokens = 40;
    slow.ttft_ms = Some(100);
    slow.duration_ms = 500;
    let mut failed = usage_request("failed", "run-1", at(2), "agent_turn");
    failed.status = UsageStatus::Failed;
    let mut other = usage_request("other", "run-2", at(3), "agent_turn");
    other.model = "other-model".into();
    let mut outside = usage_request("outside", "run-1", at(100), "agent_turn");
    outside.output_tokens = 1_000;
    storage
        .handle()
        .record_usage_requests(vec![slow, failed, other, outside])
        .unwrap();
    storage.close();

    let result = stats(
        &db,
        "requests",
        T0,
        T0 + 100,
        &["--model", "reviewer-model"],
    );
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row["provider"].as_str(), row["model"].as_str()),
        (Some("p"), Some("reviewer-model"))
    );
    assert_eq!(
        (row["attempts"].as_u64(), row["failed"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(row["failure_rate"], 0.5);
    // 40 tokens over the 400 ms between the first token and the end.
    assert_eq!(row["output_tokens_per_second"]["value"], 100.0);
    assert_eq!(row["context_tokens"], Value::Null);
    assert_eq!(
        stats(&db, "requests", T0, T0 + 100, &[])["rows"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (ok, table, _) = inspect_text(
        &db,
        &[
            "stats",
            "requests",
            "--since",
            &T0.to_string(),
            "--until",
            &(T0 + 100).to_string(),
            "--format",
            "table",
        ],
    );
    assert!(ok);
    assert!(
        table.contains("reviewer-model") && table.contains("50.0%"),
        "{table}"
    );
}

#[test]
fn stats_never_creates_migrates_or_changes_a_store_and_hides_stored_text_in_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    assert!(
        inspect(&missing, &["stats", "events"])
            .unwrap_err()
            .contains("database not found")
    );
    assert!(!missing.exists());

    let db = stats_store(dir.path());
    let before = directory_state(dir.path());
    for axis in ["tools", "requests", "events"] {
        for format in ["json", "table"] {
            let (ok, _, error) = inspect_text(
                &db,
                &[
                    "stats",
                    axis,
                    "--since",
                    &T0.to_string(),
                    "--until",
                    &(T0 + 100).to_string(),
                    "--format",
                    format,
                ],
            );
            assert!(ok, "{axis} {format}: {error}");
        }
    }
    assert!(
        directory_state(dir.path()) == before,
        "stats changed the store"
    );

    // An empty window is refused before anything is read.
    let error = inspect(&db, &["stats", "tools", "--since", "9", "--until", "9"]).unwrap_err();
    assert!(error.contains("empty or reversed"), "{error}");

    // A row that cannot be read fails the tools axis with its ID, never with its text.
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute(
            "INSERT INTO events(session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload, subkind) \
             VALUES (NULL, 1, 1, ?1, 'Tool', 'LEAK-ERR-MARKER not json', 'ToolStarted')",
            [i64::try_from(T0 + 50).unwrap()],
        )
        .unwrap();
    drop(connection);
    let (ok, stdout, stderr) = inspect_text(
        &db,
        &[
            "stats",
            "tools",
            "--since",
            &T0.to_string(),
            "--until",
            &(T0 + 100).to_string(),
        ],
    );
    assert!(!ok);
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("event") && !stderr.contains("LEAK-ERR-MARKER"),
        "{stderr}"
    );

    // An older schema is refused, not migrated.
    let connection = rusqlite::Connection::open(&db).unwrap();
    let current: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    connection
        .pragma_update(None, "user_version", current - 1)
        .unwrap();
    drop(connection);
    assert!(
        inspect(&db, &["stats", "events"])
            .unwrap_err()
            .contains("conversion command")
    );
}

fn cursor_observation(
    context_tokens: Option<u64>,
    first_reasoning_ms: Option<u64>,
) -> event_bus::CursorTransportObservation {
    event_bus::CursorTransportObservation {
        first_body_byte_ms: Some(210),
        first_reasoning_ms,
        append_count: 3,
        append_rtt_total_ms: 45,
        append_rtt_max_ms: Some(25),
        receive_blocked_on_append_ms: 12,
        http_version: Some(event_bus::CursorHttpVersion::Http11),
        connection_reused: Some(true),
        context_tokens,
        transport_path: event_bus::CursorTransportPath::RunSse,
        run_sse_reason: None,
    }
}

fn provider_terminal(
    request_id: &str,
    failed: bool,
    cursor_transport: Option<event_bus::CursorTransportObservation>,
) -> Event {
    if failed {
        Event::new(event_bus::ProviderEvent::RequestFailed {
            cursor_transport,
            detail: None,
            request_id: request_id.into(),
            provider: "cursor".into(),
            profile: None,
            protocol: "cursor-agent".into(),
            model: "model-1".into(),
            streaming: true,
            duration_ms: 80,
            failure: event_bus::ProviderFailureKind::Transport,
            run_id: Some("run-cursor".into()),
            purpose: None,
        })
    } else {
        Event::new(event_bus::ProviderEvent::RequestCompleted {
            cursor_transport,
            usage_reported: true,
            request_id: request_id.into(),
            provider: "cursor".into(),
            profile: None,
            protocol: "cursor-agent".into(),
            model: "model-1".into(),
            streaming: true,
            duration_ms: 900,
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 75,
            cache_write_tokens: 5,
            finish_reason: "stop".into(),
            run_id: Some("run-cursor".into()),
            reasoning_tokens: None,
            purpose: None,
            service_tier: None,
            access_program: None,
        })
    }
}

#[test]
fn cursor_transport_is_read_back_from_stored_completed_and_failed_rows() {
    // Given: a store holding a completed and a failed Cursor attempt, a non-Cursor attempt, and
    // their usage rows (occupancy 31 beside input 100, and one without a checkpoint).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evorch-events.db");
    let storage = Storage::open(StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let handle = storage.handle();
    for event in [
        provider_terminal(
            "req-completed",
            false,
            Some(cursor_observation(Some(31), Some(240))),
        ),
        provider_terminal("req-other", false, None),
        provider_terminal("req-failed", true, Some(cursor_observation(None, None))),
    ] {
        handle.append_stream_event("evorch-gui", &event).unwrap();
    }
    let mut with_context = usage_request("req-completed", "run-cursor", 1_500, "main");
    with_context.context_tokens = Some(31);
    with_context.input_tokens = 100;
    with_context.ttft_ms = Some(320);
    handle
        .record_usage_requests(vec![
            with_context,
            usage_request("req-failed", "run-cursor", 1_600, "main"),
        ])
        .unwrap();
    storage.close();

    // When: the completed and the failed rows are inspected apart, by the value of their kind.
    let completed = inspect(
        &path,
        &[
            "events",
            "--run",
            "run-cursor",
            "--contains",
            "RequestCompleted",
        ],
    )
    .unwrap();
    let failed = inspect(
        &path,
        &[
            "events",
            "--run",
            "run-cursor",
            "--contains",
            "RequestFailed",
        ],
    )
    .unwrap();
    let terminal = |rows: &Value, request_id: &str| -> Value {
        rows["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["payload"]["payload"]["payload"]["request_id"] == request_id)
            .unwrap_or_else(|| panic!("{request_id} is listed"))["payload"]["payload"]["payload"]
            .clone()
    };

    // Then: the Cursor rows show the observation, the other provider's row has none.
    assert_eq!(completed["events"].as_array().unwrap().len(), 2);
    let cursor = terminal(&completed, "req-completed");
    assert_eq!(
        cursor["cursor_transport"],
        serde_json::json!({
            "first_body_byte_ms": 210,
            "first_reasoning_ms": 240,
            "append_count": 3,
            "append_rtt_total_ms": 45,
            "append_rtt_max_ms": 25,
            "receive_blocked_on_append_ms": 12,
            "http_version": "http/1.1",
            "connection_reused": true,
            "context_tokens": 31,
            "transport_path": "run_sse"
        })
    );
    assert_eq!(cursor["input_tokens"], 100);
    assert!(
        terminal(&completed, "req-other")
            .get("cursor_transport")
            .is_none()
    );
    assert_eq!(failed["events"].as_array().unwrap().len(), 1);
    let partial = terminal(&failed, "req-failed");
    assert_eq!(partial["cursor_transport"]["first_body_byte_ms"], 210);
    assert_eq!(
        partial["cursor_transport"]["first_reasoning_ms"],
        Value::Null
    );
    assert_eq!(partial["cursor_transport"]["context_tokens"], Value::Null);

    // And: the observation is numbers, booleans, nulls and closed labels only.
    for observation in [&cursor["cursor_transport"], &partial["cursor_transport"]] {
        for (key, value) in observation.as_object().unwrap() {
            let closed_label = matches!(key.as_str(), "http_version" | "transport_path");
            assert!(
                value.is_null()
                    || value.is_number()
                    || value.is_boolean()
                    || (closed_label && value.is_string()),
                "{key}: {value}"
            );
        }
    }

    // And: the usage ledger row keeps the occupancy beside ttft, NULL when none was reported.
    let run = inspect(&path, &["run", "run-cursor"]).unwrap();
    let ledger = run["usage_requests"].as_array().unwrap();
    let row = |id: &str| {
        ledger
            .iter()
            .find(|row| row["request_id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(row("req-completed")["context_tokens"], 31);
    assert_eq!(row("req-completed")["ttft_ms"], 320);
    assert_eq!(row("req-completed")["input_tokens"], 100);
    assert_eq!(row("req-failed")["context_tokens"], Value::Null);
}
