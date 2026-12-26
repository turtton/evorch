use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use event_bus::event::diagnostic_codes;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, EventReceiver};

use super::*;
use crate::cost::Unpriced;
use crate::evaluator::start::{Planned, estimate_value};
use crate::inspection::{GROUP_SCHEMA, GroupRecord, Member, ProcessExit, Purpose};
use crate::pins::Overlay;

const CANDIDATE: &str = "[agents.worker.generation]\ntemperature = 0.2\n";

#[tokio::test]
async fn restart_pause_refuses_evaluation_without_approval_or_queued_launch() {
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "regression").await;
    let mut events = fixture.bus.subscribe();
    let pause = fixture.service.producers.pause();
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE}),
        )
        .await;
    assert!(result.is_error && result.content.contains("busy"));
    assert!(!fixture.user.path().join("eval").exists());
    assert!(
        events
            .drain_pending_snapshot()
            .iter()
            .all(|event| !matches!(
                event.kind,
                EventKind::Tool(ToolEvent::ApprovalRequested { .. })
            ))
    );
    assert!(fixture.service.producers.resume(pause));
    fixture.service.drain_accepted().await.unwrap();
    assert!(!fixture.service.is_busy());
    assert!(!fixture.user.path().join("eval").exists());
}

/// A stand-in for `evorch eval run`: it records its arguments in the output
/// directory, then fails for `fail-*` threads, holds `slow-*`
/// threads until the test opens the `gate` FIFO for writing and otherwise writes a finished evaluation.
pub(super) fn fake_cli(bin: &Path) -> PathBuf {
    test_support::make_fifo(bin.join("gate"));
    output::write_json(&bin.join(output::MANIFEST_FILE), &manifest(true)).unwrap();
    output::write_json(&bin.join(output::REPORT_JSON_FILE), &evaluation_report()).unwrap();
    // The Nix build sandbox has neither /bin/sh nor /usr/bin/env.
    let sh = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("sh"))
        .find(|sh| sh.is_file())
        .expect("sh on PATH");
    let script = format!(
        r#"#!{sh}
prev=
for arg in "$@"; do
  case "$prev" in
    --output) out=$arg ;;
    --thread) thread=$arg ;;
  esac
  prev=$arg
done
mkdir -p "$out"
printf '%s\n' "$@" > "$out/args.txt"
case "$thread" in
  fail-*) echo "replay failed: model gpt-test is unavailable" >&2; exit 3 ;;
  slow-*) read _ < "{gate}" ;;
esac
cp "{bin}/{manifest}" "{bin}/{report}" "$out/"
"#,
        sh = sh.display(),
        gate = bin.join("gate").display(),
        bin = bin.display(),
        manifest = output::MANIFEST_FILE,
        report = output::REPORT_JSON_FILE,
    );
    let cli = bin.join("evorch");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    cli
}

/// The approvals requested so far, read from what the bus already holds: a call has
/// returned, so any it made are there.
fn approvals_requested(events: &mut EventReceiver) -> usize {
    events
        .drain_pending_snapshot()
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::Tool(ToolEvent::ApprovalRequested { .. })
            )
        })
        .count()
}

async fn finished_diagnostic(events: &mut EventReceiver) -> DiagnosticEvent {
    loop {
        if let EventKind::Diagnostic(diagnostic) = events.recv().await.unwrap().kind
            && diagnostic.code == diagnostic_codes::EVALUATION_FINISHED
        {
            return diagnostic;
        }
    }
}

fn started(result: &ToolResult) -> Value {
    assert!(!result.is_error, "eval_start failed: {}", result.content);
    serde_json::from_str(&result.content).unwrap()
}

fn args_of(dir: &Value) -> Vec<String> {
    let args = std::fs::read_to_string(Path::new(dir.as_str().unwrap()).join("args.txt")).unwrap();
    args.lines().map(str::to_owned).collect()
}

/// Let the held `slow-*` replays finish: the writer closing the gate is what they wait for.
async fn release_slow(fixture: &Fixture) {
    let gate = fixture._bin.path().join("gate");
    tokio::task::spawn_blocking(move || {
        drop(std::fs::OpenOptions::new().write(true).open(gate).unwrap());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unpinned_threads_and_unusable_overlays_are_refused_without_asking() {
    // Given: a pinned sample and a recorded thread that is not one.
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;
    fixture.thread("thread-2").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let mut events = fixture.bus.subscribe();

    // When: evaluations are started for the unpinned thread, with an overlay that
    // is not TOML, one that changes the evaluation itself, and one that swaps no role.
    let start =
        |thread_id: &str, candidate: &str| json!({"thread_id": thread_id, "candidate": candidate});
    let unpinned = fixture
        .call_in_run("eval_start", start("thread-2", CANDIDATE))
        .await;
    let broken = fixture
        .call_in_run("eval_start", start("thread-1", "[agents.worker"))
        .await;
    let forbidden = fixture
        .call_in_run(
            "eval_start",
            start("thread-1", "[eval]\nrepeat_target = 9\n"),
        )
        .await;
    let unchanged = fixture
        .call_in_run(
            "eval_start",
            start("thread-1", "[sandbox]\nweb_tools_enabled = false\n"),
        )
        .await;
    let regression = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE, "regression_thread_ids": ["thread-2"]}),
        )
        .await;

    // Then: each is refused with its reason, nothing asked the user and nothing started.
    assert!(
        unpinned.is_error && unpinned.content.contains("not an evaluation sample"),
        "{}",
        unpinned.content
    );
    assert!(broken.is_error && broken.content.contains("unusable"));
    assert!(
        forbidden.is_error && forbidden.content.contains("`eval` cannot be changed"),
        "{}",
        forbidden.content
    );
    assert!(
        unchanged.is_error && unchanged.content.contains("changes nothing"),
        "{}",
        unchanged.content
    );
    assert!(regression.is_error && regression.content.contains("thread-2"));
    assert_eq!(approvals_requested(&mut events), 0);
    assert!(!fixture.user.path().join("eval").exists());
}

#[test]
fn estimates_multiply_each_original_cost_by_its_replays() {
    // Given: a target sample replayed three times and a regression sample replayed once,
    // whose original included subscription requests and an unpriced model.
    let planned = |thread_id: &str, purpose, repeat, cost| Planned {
        thread_id: thread_id.into(),
        role: runtime::Role::Worker,
        sample_hash: String::new(),
        purpose,
        problem: "slow".into(),
        repeat,
        cost,
        project_root: PathBuf::from("/project"),
        _probe: None,
    };
    let plan = [
        planned(
            "thread-1",
            Purpose::Target,
            3,
            Cost {
                unreported: Vec::new(),
                unrecorded: Vec::new(),
                unfinished: Vec::new(),
                usd: 2.0,
                api_equivalent_usd: 0.0,
                unpriced: Vec::new(),
            },
        ),
        planned(
            "thread-2",
            Purpose::Regression,
            1,
            Cost {
                unreported: Vec::new(),
                unrecorded: Vec::new(),
                unfinished: Vec::new(),
                usd: 0.5,
                api_equivalent_usd: 0.5,
                unpriced: vec![Unpriced {
                    provider: "local".into(),
                    profile: None,
                    model: "llama".into(),
                    requests: 2,
                }],
            },
        ),
    ];

    // When: the estimate is computed.
    let estimate = estimate_value(&plan);

    // Then: every replay of baseline and candidate costs the original again, and the
    // marks of the regression sample carry into the total.
    let target = &estimate["threads"][0];
    assert_eq!(target["replays"], 6);
    assert_eq!(target["estimate"]["usd"], 12.0);
    assert_eq!(target["estimate"]["complete"], true);
    assert_eq!(target["estimate"]["api_equivalent"], false);
    let regression = &estimate["threads"][1];
    assert_eq!(regression["purpose"], "regression");
    assert_eq!(regression["replays"], 2);
    assert_eq!(regression["original_cost"]["usd"], Value::Null);
    assert_eq!(regression["original_cost"]["priced_usd"], 0.5);
    assert_eq!(regression["estimate"]["usd"], Value::Null);
    assert_eq!(regression["estimate"]["priced_usd"], 1.0);
    assert_eq!(regression["estimate"]["api_equivalent"], true);
    assert_eq!(regression["estimate"]["complete"], false);
    assert_eq!(
        regression["estimate"]["unpriced_models"],
        "local/llama (4 requests)"
    );
    assert_eq!(estimate["total"]["usd"], Value::Null);
    assert_eq!(estimate["total"]["priced_usd"], 13.0);
    assert_eq!(estimate["total"]["api_equivalent"], true);
    assert_eq!(estimate["total"]["complete"], false);
    assert!(estimate["note"].as_str().unwrap().contains("estimate"));
}

#[tokio::test]
async fn an_evaluation_starts_without_approval_and_reports_its_cost_and_limits() {
    // Given: a pinned sample whose original cost $2.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let mut events = fixture.bus.subscribe();

    // When: an evaluation of two repeats is started, with no one to answer an approval.
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE, "repeat": 2}),
        )
        .await;
    let value = started(&result);
    let _ = fixture.notice().await;

    // Then: nothing was put to the user, and the result carries what the Evaluator tells
    // the user: the estimate, the budget in money, what is billed outside it
    // and when the evaluation stops.
    assert_eq!(approvals_requested(&mut events), 0);
    assert_eq!(value["estimate"]["total"]["usd"], 8.0);
    assert_eq!(value["estimate"]["threads"][0]["replays"], 4);
    assert_eq!(value["swapped_roles"][0]["role"], "worker");
    let limits = value["user_cost_summary"].as_str().unwrap();
    // The model sees the last 16 KiB of a long result, so this text is the last key.
    let at = |key: &str| result.content.find(&format!("\"{key}\":")).unwrap();
    for earlier in [
        "changes",
        "estimate",
        "evaluations",
        "group",
        "note",
        "swapped_roles",
    ] {
        assert!(at("user_cost_summary") > at(earlier), "{earlier}");
    }
    for expected in [
        "Estimated total: $8.0000",
        "Runs: 4 replays (1 threads × baseline and candidate × repeat)",
        "2 judged pairs",
        "Models the agents run on: main/gpt-test",
        "Budget per replay, over its whole delegation tree: $20.00 of agent requests, 500 tool calls, 20 user turns, 3600 s",
        "up to $20.00 per replay, $80.00 for all 4 replays",
        "not a hard spending limit",
        "Billed separately, in neither figure above: the simulated user",
        "the judge (main/gpt-test; about 3 requests per pair, so about 6 in all",
        "Stops: a replay ends as incomplete when it reaches any budget limit",
    ] {
        assert!(limits.contains(expected), "{expected:?} in {limits}");
    }
}

#[tokio::test]
async fn a_common_overlay_reaches_both_sides() {
    // Given: a pinned sample, a common overlay that fixes the worker's effort and a candidate.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let common = "[agents.worker.generation]\nmax_tokens = 4000\n";

    // When: the evaluation is started.
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE, "common": common, "repeat": 1}),
        )
        .await;
    let value = started(&result);

    // Then: the process got the common overlay as a file next to the candidate.
    let [target] = value["evaluations"].as_array().unwrap().as_slice() else {
        panic!("one evaluation: {value}");
    };
    let _ = fixture.notice().await;
    let args = args_of(&target["dir"]);
    let at = args.iter().position(|arg| arg == "--common").unwrap();
    assert_eq!(std::fs::read_to_string(&args[at + 1]).unwrap(), common);
}

#[tokio::test]
async fn a_common_overlay_may_set_only_models_and_roles() {
    // Given: a pinned sample.
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let mut events = fixture.bus.subscribe();

    // When: the common overlay tries to change the sandbox or the budget.
    let refused = |common: &str| {
        fixture.call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE, "common": common}),
        )
    };
    let sandbox = refused("[sandbox]\nweb_tools_enabled = false\n").await;
    let eval = refused("[eval.budget]\nmax_tokens = 1\n").await;

    // Then: both are refused without asking.
    for result in [sandbox, eval] {
        assert!(
            result.is_error && result.content.contains("cannot be set by a common overlay"),
            "{}",
            result.content
        );
    }
    assert_eq!(approvals_requested(&mut events), 0);
}

#[tokio::test]
async fn invalid_description_candidates_and_a_candidate_with_no_effect_are_refused_before_asking() {
    // Given: a pinned sample, a candidate that sets a description for a tool that is not a
    // fixed builtin, and one that only restates what the baseline already has.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let mut events = fixture.bus.subscribe();

    // When: each is started.
    let start = |candidate: String| {
        fixture.call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": candidate}),
        )
    };
    let run_js =
        start("[model_tool_descriptions.main.gpt-test]\nrun_js = \"Read files.\"\n".into()).await;
    let restated = start("[agents.worker]\n".into()).await;

    // Then: both are invalid comparisons, and none reached the user.
    assert!(
        run_js.is_error && run_js.content.contains("not a fixed builtin"),
        "{}",
        run_js.content
    );
    assert!(
        restated.is_error && restated.content.contains("changes nothing"),
        "{}",
        restated.content
    );
    assert_eq!(approvals_requested(&mut events), 0);
    assert!(!fixture.user.path().join("eval").exists());
}

#[tokio::test]
async fn a_description_only_candidate_is_started_as_a_description_change() {
    // Given: a pinned sample, and a candidate that only rewrites the description of `read`
    // for the model the worker uses.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let candidate = "[model_tool_descriptions.main.gpt-test]\nread = \"Read files.\"\n";

    // When: the evaluation is started.
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": candidate, "repeat": 1}),
        )
        .await;
    let value = started(&result);

    // Then: no role is reported as swapped, the description change and the roles it reaches are.
    assert_eq!(value["swapped_roles"], json!([]));
    assert_eq!(value["changes"]["tool_descriptions"][0]["tool"], "read");
    assert_eq!(
        value["changes"]["affected_roles"],
        json!(["orchestrator", "worker"])
    );
    let _ = fixture.notice().await;
}

#[tokio::test]
async fn an_evaluation_runs_every_sample_and_reports_once() {
    // Given: a pinned target sample and a pinned regression sample whose replay fails.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.thread("fail-2").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    fixture.pin("fail-2", "slow").await;
    let mut events = fixture.bus.subscribe();

    // When: the evaluation is started.
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({
                "thread_id": "thread-1",
                "candidate": CANDIDATE,
                "regression_thread_ids": ["fail-2"],
                "repeat": 3,
            }),
        )
        .await;
    let value = started(&result);
    let (run_id, notice) = fixture.notice().await;
    let diagnostic = finished_diagnostic(&mut events).await;

    // Then: one `eval run` per sample started with its own output directory under
    // eval/, the candidate file, the database and the user configuration.
    let group = value["group"].as_str().unwrap();
    let [target, regression] = value["evaluations"].as_array().unwrap().as_slice() else {
        panic!("two evaluations: {value}");
    };
    assert_eq!(target["purpose"], "target");
    assert_eq!(regression["purpose"], "regression");
    let eval = fixture.user.path().join("eval");
    let candidate = eval.join(".groups").join(group).join("candidate.toml");
    assert_eq!(std::fs::read_to_string(&candidate).unwrap(), CANDIDATE);
    let dir = target["dir"].as_str().unwrap();
    assert!(Path::new(dir).starts_with(&eval), "{dir}");
    let expected = |thread_id: &str, problem: &str, repeat: &str, dir: &str, digest: &str| {
        [
            "eval",
            "run",
            "--thread",
            thread_id,
            "--candidate",
            &candidate.display().to_string(),
            "--approved-digest",
            digest,
            "--problem",
            problem,
            "--repeat",
            repeat,
            "--output",
            dir,
            "--user-config",
            &fixture.user.path().display().to_string(),
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let digest_of = |value: &Value| {
        let args = args_of(value);
        let at = args
            .iter()
            .position(|arg| arg == "--approved-digest")
            .unwrap();
        args[at + 1].clone()
    };
    let (target_digest, regression_digest) =
        (digest_of(&target["dir"]), digest_of(&regression["dir"]));
    for digest in [&target_digest, &regression_digest] {
        assert!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "{digest}"
        );
    }
    assert_ne!(
        target_digest, regression_digest,
        "each sample is pinned to its own inputs"
    );
    assert_eq!(
        args_of(&target["dir"]),
        expected(
            "thread-1",
            "skipped the failing test",
            "3",
            dir,
            &target_digest
        )
    );
    assert_eq!(
        args_of(&regression["dir"]),
        expected(
            "fail-2",
            "slow",
            "1",
            regression["dir"].as_str().unwrap(),
            &regression_digest
        )
    );

    // Then: exactly one notice reached the starting run with each evaluation's outcome,
    // the failed one with its exit status and the end of its stderr.
    assert_eq!(run_id, "run-7");
    assert!(notice.contains(&format!("Evaluation group {group} finished: 1 of 2")));
    assert!(notice.contains(&format!("- target thread-1: report in {dir}; ")));
    assert!(notice.contains(
        "- regression fail-2: failed (exit code 3); stderr ends with: replay failed: model gpt-test is unavailable"
    ));
    assert_eq!(diagnostic.severity, DiagnosticSeverity::Warning);
    assert_eq!(diagnostic.run_id.as_deref(), Some("run-7-root"));
    // The diagnostic follows the delivery, so a second notice would already be queued.
    assert_eq!(fixture.pending_notices(), 0);

    // Then: the group's report shows both outcomes.
    let detail = fixture.json("eval_report", json!({"group": group})).await;
    assert_eq!(detail["evaluations"][0]["state"], "finished");
    assert!(
        detail["evaluations"][0]["report"]
            .as_str()
            .unwrap()
            .contains("cost baseline")
    );
    assert_eq!(detail["evaluations"][1]["state"], "failed");
    assert_eq!(detail["evaluations"][1]["failure"], "exit code 3");
    assert!(
        detail["evaluations"][1]["stderr_tail"]
            .as_str()
            .unwrap()
            .contains("unavailable")
    );
    assert_eq!(detail["candidate"], CANDIDATE);
    assert_eq!(
        detail["note"],
        groups::NOTE_RESULT,
        "an ended group is its own result"
    );
}

#[tokio::test]
async fn a_group_is_registered_for_its_starter_before_any_process_starts_and_its_notice_follows() {
    // Given: a pinned sample.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let mut events = fixture.bus.subscribe();

    // When: the evaluation is started and runs to its end.
    let value = started(
        &fixture
            .call_in_run(
                "eval_start",
                json!({"thread_id": "thread-1", "candidate": CANDIDATE}),
            )
            .await,
    );
    let group = value["group"].as_str().unwrap();
    finished_diagnostic(&mut events).await;

    // Then: the host registered the group for the starting run while the evaluation
    // directory did not exist yet, and its notice then went through that registration.
    assert_eq!(
        *fixture.host.log.lock().unwrap(),
        [
            format!("watch run-7 {group} started=false"),
            "notice run-7".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_group_the_host_cannot_track_is_refused_before_anything_starts() {
    // Given: a host that refuses to register the group for the starting run.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    *fixture.host.watch_refusal.lock().unwrap() = Some("the run is gone".into());

    // When: the evaluation is started.
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE}),
        )
        .await;

    // Then: it fails with the reason and no process, directory or notice was made.
    assert!(result.is_error && result.content.contains("the run is gone"));
    assert!(!fixture.user.path().join("eval").exists());
    assert_eq!(fixture.pending_notices(), 0);
}

#[tokio::test]
async fn running_groups_show_progress_and_unfinished_ones_from_earlier_sessions_are_interrupted() {
    // Given: a group whose replay is still running, and a group an earlier GUI
    // session left unfinished.
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("slow-1").await;
    fixture.pin("slow-1", "slow").await;
    let value = started(
        &fixture
            .call_in_run(
                "eval_start",
                json!({"thread_id": "slow-1", "candidate": CANDIDATE, "repeat": 1}),
            )
            .await,
    );
    let group = value["group"].as_str().unwrap();
    let running = PathBuf::from(value["evaluations"][0]["dir"].as_str().unwrap());
    std::fs::create_dir_all(&running).unwrap();
    output::write_json(&running.join(output::MANIFEST_FILE), &manifest(false)).unwrap();
    let eval = fixture.user.path().join("eval");
    let stale = eval.join("20200101-000000-thread-1");
    std::fs::create_dir_all(&stale).unwrap();
    output::write_json(&stale.join(output::MANIFEST_FILE), &manifest(false)).unwrap();
    let earlier = eval.join(".groups").join("20200101-000000-abcdef");
    std::fs::create_dir_all(&earlier).unwrap();
    let record = GroupRecord {
        schema: GROUP_SCHEMA,
        id: "20200101-000000-abcdef".into(),
        run_id: "run-1".into(),
        started_at: "2020-01-01T00:00:00.000Z".into(),
        candidate: earlier.join("candidate.toml"),
        members: vec![Member {
            thread_id: "thread-1".into(),
            purpose: Purpose::Target,
            repeat: 1,
            dir: stale.clone(),
            pid: Some(1),
            stdout: earlier.join("0.stdout.log"),
            stderr: earlier.join("0.stderr.log"),
            exit: None,
        }],
        finished_at: None,
        notice: None,
    };
    output::write_json(&earlier.join("group.json"), &record).unwrap();

    // When: the running group and the whole listing are read.
    let detail = fixture.json("eval_report", json!({"group": group})).await;
    let listed = fixture.json("eval_report", json!({})).await;
    release_slow(&fixture).await;

    // Then: the running group shows its progress; the earlier one is interrupted.
    assert_eq!(detail["finished_at"], Value::Null);
    assert_eq!(detail["evaluations"][0]["state"], "running");
    assert_eq!(detail["evaluations"][0]["progress"]["planned_runs"], 2);
    assert_eq!(detail["evaluations"][0]["progress"]["finished_runs"], 0);
    assert_eq!(detail["note"], groups::NOTE_RUNNING);
    let state = |name: &str| {
        listed["evaluations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|evaluation| evaluation["dir"] == name)
            .map(|evaluation| evaluation["state"].clone())
    };
    let running_name = running.file_name().unwrap().to_str().unwrap();
    assert_eq!(state(running_name), Some(json!("running")));
    assert_eq!(
        state("20200101-000000-thread-1"),
        Some(json!("interrupted"))
    );
    let groups = listed["groups"].as_array().unwrap();
    assert_eq!(groups[0]["group"], group);
    assert_eq!(groups[0]["evaluations"][0]["state"], "running");
    assert_eq!(groups[1]["evaluations"][0]["state"], "interrupted");
    assert!(
        fixture
            .call("eval_report", json!({"group": "../escape"}))
            .await
            .is_error
    );

    // Then: once the replay is released and ends, the group reports its result.
    let (_, notice) = fixture.notice().await;
    assert!(
        notice.contains("1 of 1 evaluations produced a report"),
        "{notice}"
    );
    let ended = fixture.json("eval_report", json!({"group": group})).await;
    assert_eq!(ended["evaluations"][0]["state"], "finished");
    assert_eq!(ended["note"], groups::NOTE_RESULT);
}

#[test]
fn the_cli_is_found_beside_the_gui_or_else_on_the_path() {
    // Given: a GUI with an executable CLI beside it, one with a non-executable file
    // there, and a PATH directory holding the CLI.
    let executable = |dir: &Path, mode| {
        std::fs::create_dir_all(dir).unwrap();
        let cli = dir.join("evorch");
        std::fs::write(&cli, "").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(mode)).unwrap();
        cli
    };
    let root = tempfile::tempdir().unwrap();
    let beside = executable(&root.path().join("bundle"), 0o755);
    let plain = executable(&root.path().join("plain"), 0o644);
    let on_path = executable(&root.path().join("path"), 0o755);
    let path = std::env::join_paths([root.path().join("empty"), root.path().join("path")]).unwrap();

    // When / Then: the sibling wins, a non-executable sibling falls back to PATH,
    // and with neither the error names where the CLI was expected.
    let gui = |dir: &str| root.path().join(dir).join("evorch-gui");
    assert_eq!(find_cli(Some(&gui("bundle")), Some(&path)), Ok(beside));
    assert_eq!(find_cli(Some(&gui("plain")), Some(&path)), Ok(on_path));
    let missing = find_cli(Some(&gui("plain")), None).unwrap_err();
    assert!(missing.contains(&plain.display().to_string()), "{missing}");
}

#[tokio::test]
async fn groups_from_other_processes_are_judged_by_their_files_not_assumed_running() {
    // Given: three groups no process of this session launched: one with a finished
    // manifest and report but no recorded exit, one unfinished, and one whose
    // process was killed before it reported.
    let fixture = Fixture::new();
    let eval = fixture.user.path().join("eval");
    let group = |id: &str, dir: &str, exit: Option<ProcessExit>, report: bool, finished: bool| {
        let dir = eval.join(dir);
        let home = eval.join(".groups").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        output::write_json(&dir.join(output::MANIFEST_FILE), &manifest(finished)).unwrap();
        if report {
            output::write_json(&dir.join(output::REPORT_JSON_FILE), &evaluation_report()).unwrap();
        }
        std::fs::write(home.join("0.stderr.log"), "boom\n").unwrap();
        let record = GroupRecord {
            schema: GROUP_SCHEMA,
            id: id.into(),
            run_id: "run-1".into(),
            started_at: "2020-01-01T00:00:00.000Z".into(),
            candidate: home.join("candidate.toml"),
            members: vec![Member {
                thread_id: "thread-1".into(),
                purpose: Purpose::Target,
                repeat: 1,
                dir,
                pid: Some(1),
                stdout: home.join("0.stdout.log"),
                stderr: home.join("0.stderr.log"),
                exit,
            }],
            finished_at: None,
            notice: None,
        };
        output::write_json(&home.join("group.json"), &record).unwrap();
    };
    group("20200101-000000-aaaaaa", "done", None, true, true);
    group("20200102-000000-bbbbbb", "unfinished", None, false, false);
    let killed = ProcessExit {
        code: None,
        signal: Some(9),
        error: None,
        finished_at: "2020-01-02T00:00:00.000Z".into(),
    };
    group(
        "20200103-000000-cccccc",
        "killed",
        Some(killed),
        false,
        false,
    );

    // When: each group is read.
    let read = |id: &'static str| fixture.json("eval_report", json!({"group": id}));
    let done = read("20200101-000000-aaaaaa").await;
    let unfinished = read("20200102-000000-bbbbbb").await;
    let killed = read("20200103-000000-cccccc").await;

    // Then: a finished report is finished, an unconfirmed process is not running, and a
    // killed one failed with the end of its stderr.
    assert_eq!(done["evaluations"][0]["state"], "finished");
    assert_eq!(done["evaluations"][0]["phase"], "finished");
    assert!(done["evaluations"][0]["report"].is_string());
    assert_eq!(unfinished["evaluations"][0]["state"], "interrupted");
    assert_eq!(unfinished["evaluations"][0]["phase"], "unverified");
    assert_eq!(
        unfinished["note"],
        groups::NOTE_UNTRACKED,
        "no completion is coming for a group this process does not run"
    );
    assert_eq!(done["note"], groups::NOTE_RESULT);
    assert_eq!(killed["evaluations"][0]["state"], "failed");
    assert_eq!(killed["evaluations"][0]["failure"], "killed by signal 9");
    assert_eq!(killed["evaluations"][0]["stderr_tail"], "boom");
    assert_eq!(killed["evaluations"][0]["progress"]["finished_runs"], 0);
}

// Given: an evaluation launch parked on its blocking thread / When: the caller
// is dropped and a restart waits for the producers to drain / Then: the launch's
// producer permit is still held, so the restart cannot see the producers drained
// before the launch registers its evaluations, and it is released only once the
// launch returns.
#[tokio::test]
async fn an_abandoned_launch_keeps_its_producer_permit_until_it_returns() {
    let gate = runtime::producer::ProducerGate::default();
    let permit = gate.try_enter().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let caller = tokio::spawn(crate::evaluator::start::launch_holding(permit, move || {
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        Ok(7)
    }));
    tokio::task::spawn_blocking(move || entered_rx.recv())
        .await
        .unwrap()
        .unwrap();

    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert_eq!(gate.active(), 1, "the permit left with the caller");
    let mut drained = std::pin::pin!(gate.drained());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::future::Future::poll(drained.as_mut(), cx).is_pending()
        ))
        .await,
        "the producers drained while a launch was still running"
    );

    release_tx.send(()).unwrap();
    drained.await;
    assert_eq!(gate.active(), 0);
}

const TWO_PROVIDERS: &str = r#"version = 3

[providers.main]
provider_type = "openai"
default_model = "gpt-test"
models = [{ id = "gpt-test", enabled = true, input_price = 2.0, output_price = 10.0, cache_read_price = 0.2, cache_write_price = 2.5 }]

[providers.child]
provider_type = "openai"
default_model = "gpt-child"
models = [{ id = "gpt-child", enabled = true, input_price = 3.0, output_price = 15.0, cache_read_price = 0.3, cache_write_price = 3.5 }]

[routing.routes]
worker = [{ profile = "main", model = "gpt-test" }]
orchestrator = [{ profile = "main", model = "gpt-test" }]
explorer = [{ profile = "child", model = "gpt-child" }]

[role_profiles.post_capture.agents.worker.generation]
max_tokens = 123
"#;

/// What `eval_start` reported of the cost and limits of an evaluation of thread-1, and the
/// digest of the inputs it pinned for the run.
async fn started_cost_and_digest(fixture: &Fixture, common: Option<&str>) -> (String, String) {
    let mut args = json!({"thread_id": "thread-1", "candidate": CANDIDATE, "repeat": 1});
    if let Some(common) = common {
        args["common"] = json!(common);
    }
    let value = started(&fixture.call_in_run("eval_start", args).await);
    let _ = fixture.notice().await;
    let run = args_of(&value["evaluations"][0]["dir"]);
    let at = run
        .iter()
        .position(|arg| arg == "--approved-digest")
        .unwrap();
    (
        value["user_cost_summary"].as_str().unwrap().to_owned(),
        run[at + 1].clone(),
    )
}

#[tokio::test]
async fn the_reported_models_and_the_pinned_digest_follow_the_rebuilt_start_and_every_role() {
    // Given: a pinned sample, and an explorer that runs on a model no change touches.
    let fixture = Fixture::new();
    std::fs::write(fixture.user.path().join("config.toml"), TWO_PROVIDERS).unwrap();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let (before, digest_before) = started_cost_and_digest(&fixture, None).await;

    // When: the live checkout selects a role profile after the thread's start was recorded.
    let live = fixture.project().join(".agents/evorch");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join("config.toml"), "role_profile = 'post_capture'\n").unwrap();
    let (_, digest_after) = started_cost_and_digest(&fixture, None).await;

    // Then: the replays would not see it, so neither the pinned digest nor the reported
    // models change, and the unchanged child role's model is reported and priced.
    assert_eq!(digest_before, digest_after);
    assert!(
        before.contains("Models the agents run on: child/gpt-child, main/gpt-test"),
        "{before}"
    );
    assert!(
        before.contains("$20.00 of agent requests")
            && before.contains("up to $20.00 per replay, $40.00 for all 2 replays"),
        "{before}"
    );
    assert!(
        !before.contains("may undercount"),
        "every reported model is priced: {before}"
    );
}

#[tokio::test]
async fn the_simulator_and_the_judge_reported_are_the_users_not_the_common_overlays() {
    // Given: a common overlay that moves the worker to another model for both groups.
    let fixture = Fixture::new();
    std::fs::write(fixture.user.path().join("config.toml"), TWO_PROVIDERS).unwrap();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    let common = "[routing.routes]\nworker = [{ profile = \"child\", model = \"gpt-child\" }]\n\
                  orchestrator = [{ profile = \"child\", model = \"gpt-child\" }]\n";

    // When: the evaluation is started.
    let (summary, _) = started_cost_and_digest(&fixture, Some(common)).await;

    // Then: the agents run on the common overlay's model, while the simulated user and the
    // judge, which the runner and the report resolve from the user's configuration alone,
    // are reported on the user's models.
    assert!(
        summary.contains("the simulated user (main/gpt-test;"),
        "{summary}"
    );
    assert!(summary.contains("the judge (main/gpt-test;"), "{summary}");
    assert!(
        summary.contains("Models the agents run on: child/gpt-child, main/gpt-test")
            || summary.contains("Models the agents run on: child/gpt-child"),
        "{summary}"
    );
}

#[tokio::test]
async fn a_launched_group_is_seen_running_and_never_finished_without_its_notice_being_accounted_for()
 {
    // Given: a launched group whose replay is held, read through the monitor of the service.
    use crate::inspection::{Artifact, EvaluationInspector, GroupPhase, MemberPhase};
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("slow-1").await;
    fixture.pin("slow-1", "slow").await;
    let mut events = fixture.bus.subscribe();
    let value = started(
        &fixture
            .call_in_run(
                "eval_start",
                json!({"thread_id": "slow-1", "candidate": CANDIDATE, "repeat": 1}),
            )
            .await,
    );
    let group = value["group"].as_str().unwrap().to_owned();
    let running = PathBuf::from(value["evaluations"][0]["dir"].as_str().unwrap());
    std::fs::create_dir_all(&running).unwrap();
    output::write_json(&running.join(output::MANIFEST_FILE), &manifest(false)).unwrap();
    let inspector = EvaluationInspector::new(fixture.user.path().join("eval"))
        .with_monitor(fixture.monitor.clone());
    let read = |inspector: &EvaluationInspector| match inspector.group(&group) {
        Artifact::Present(snapshot) => snapshot,
        other => panic!("the group is not readable: {other:?}"),
    };

    // When: it is read while the replay holds.
    let held = read(&inspector);

    // Then: the group and its member are running, and the notice is still to come.
    assert_eq!(held.phase, GroupPhase::Running);
    assert!(
        held.members[0].phase.is_active(),
        "{:?}",
        held.members[0].phase
    );
    assert_eq!(held.notice, None);
    assert!(held.notice_pending);

    // When: the replay ends and the finished event is seen.
    release_slow(&fixture).await;
    finished_diagnostic(&mut events).await;
    let after = read(&inspector);

    // Then: a finished group is never reported with neither a notice nor a pending one.
    assert!(
        after.notice.is_some() || after.notice_pending,
        "{:?} {:?}",
        after.phase,
        after.notice
    );
    assert_ne!(after.members[0].phase, MemberPhase::Unverified);

    // When: the service has dealt with every notice write.
    fixture.service.shutdown().await.unwrap();
    let settled = read(&inspector);

    // Then: the notice is recorded as delivered and nothing is pending.
    assert_eq!(settled.phase, GroupPhase::Finished);
    assert_eq!(
        settled.notice.as_deref(),
        Some("notice delivered to run-7-root")
    );
    assert!(!settled.notice_pending);

    // And: a process that did not launch the group sees it from its files alone, with no pending notice.
    let restarted = read(&EvaluationInspector::new(fixture.user.path().join("eval")));
    assert!(!restarted.notice_pending);
    assert_eq!(
        restarted.notice.as_deref(),
        Some("notice delivered to run-7-root")
    );
}

const ROUTED: &str = "\n[routing.routes]\nworker = [{ profile = \"main\", model = \"gpt-test\" }]\norchestrator = [{ profile = \"main\", model = \"gpt-test\" }]\n";

/// A fixture with the pinned sample `thread-1` under `CONFIG` followed by `extra`.
async fn configured(extra: &str) -> Fixture {
    let fixture = Fixture::new();
    write_config(&fixture, &format!("{CONFIG}{extra}"));
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    fixture
}

fn write_config(fixture: &Fixture, text: &str) {
    std::fs::write(fixture.user.path().join("config.toml"), text).unwrap();
}

/// `eval_start` of thread-1 with `candidate` must refuse, having created no
/// group, held nothing for a job and started no process.
async fn refused(fixture: &Fixture, candidate: &str) -> String {
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": candidate}),
        )
        .await;
    assert!(result.is_error, "{}", result.content);
    assert!(!fixture.user.path().join("eval").exists());
    assert!(fixture.service.pending_runs().is_empty());
    result.content
}

async fn starts(fixture: &Fixture) {
    let value = started(
        &fixture
            .call_in_run(
                "eval_start",
                json!({"thread_id": "thread-1", "candidate": CANDIDATE, "repeat": 1}),
            )
            .await,
    );
    assert_eq!(value["started"], true);
    let _ = fixture.notice().await;
}

/// The first file under `dir` that holds `needle`, the user's `config.toml` aside.
fn written(dir: &Path, needle: &str) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir).unwrap().find_map(|entry| {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            return written(&path, needle);
        }
        let holds = entry.file_name() != "config.toml"
            && std::fs::read(&path)
                .unwrap()
                .windows(needle.len())
                .any(|window| window == needle.as_bytes());
        holds.then_some(path)
    })
}

#[tokio::test]
async fn a_provider_url_with_an_embedded_credential_refuses_the_start_and_is_not_kept() {
    // Given: a provider no chain uses, with a password written into its URL.
    let leaky = "\n[providers.spare]\nprovider_type = \"openai-compatible\"\n\
                 base_url = \"https://user:hunter2@host.example/v1\"\n";
    let fixture = configured(&format!("{ROUTED}{leaky}")).await;

    // When: the evaluation is started.
    let reason = refused(&fixture, CANDIDATE).await;

    // Then: the provider is named, the secret is not, and no file holds it.
    assert!(
        reason.contains("cannot pin the inputs of thread-1")
            && reason.contains("base_url of provider `spare`"),
        "{reason}"
    );
    assert!(!reason.contains("hunter2"), "{reason}");
    assert_eq!(written(fixture.user.path(), "hunter2"), None);

    // And: the same provider without the credential in its URL does not stop it.
    let clean = leaky.replace("user:hunter2@", "");
    write_config(&fixture, &format!("{CONFIG}{ROUTED}{clean}"));
    starts(&fixture).await;
}

#[tokio::test]
async fn a_chain_that_does_not_resolve_fails_the_start_with_its_reason() {
    // Given: no route for the worker.
    let fixture = configured("").await;

    // When / Then: the start names the thread and the route, and nothing was made.
    let reason = refused(&fixture, CANDIDATE).await;
    assert!(
        reason.contains("the evaluation cannot start: thread thread-1 (baseline)")
            && reason.contains("unknown logical model: worker"),
        "{reason}"
    );
}

const COMPLETIONS: &str = r#"version = 3

[providers.main]
provider_type = "openai-compatible"
api_protocol = "openai-completions"
base_url = "http://127.0.0.1:1/v1"
credential = { type = "env", var = "OPENAI_API_KEY" }
default_model = "gpt-test"
models = [{ id = "gpt-test", enabled = true }]

[routing.routes]
orchestrator = [{ profile = "main" }]
"#;

#[tokio::test]
async fn a_route_the_protocol_cannot_send_is_not_a_usable_member() {
    // Given: the worker's only candidate asks for a tier its protocol cannot carry.
    let fixture = Fixture::new();
    let ultrafast = "worker = [{ profile = \"main\", speed = \"ultrafast\" }]\n";
    write_config(&fixture, &format!("{COMPLETIONS}{ultrafast}"));
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;

    // When / Then: it is refused although its provider can be signed in to.
    let reason = refused(&fixture, CANDIDATE).await;
    assert!(
        reason.contains("no member of `worker` can be used") && reason.contains("ultrafast"),
        "{reason}"
    );

    // When: the chain has another member that can be sent.
    let both = "worker = [{ profile = \"main\", speed = \"ultrafast\" }, { profile = \"main\" }]\n";
    write_config(&fixture, &format!("{COMPLETIONS}{both}"));

    // Then: one usable member is enough.
    starts(&fixture).await;
}

const NOT_SIGNED_IN: &str = r#"
[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-4-5"]
default_model = "claude-sonnet-4-5"

[routing.routes]
worker = [{ profile = "main", model = "gpt-test" }]
orchestrator = [{ profile = "main", model = "gpt-test" }]
sdk = [{ profile = "claude" }]
"#;

#[tokio::test]
async fn the_judge_needs_a_member_that_can_sign_in() {
    // Given: a judge whose only member is a subscription that is not set up.
    let only = "\n[eval.judge]\nmodels = [{ route = \"sdk\" }]\n";
    let fixture = configured(&format!("{NOT_SIGNED_IN}{only}")).await;

    // When / Then: it is refused, naming the judge and the profile.
    let reason = refused(&fixture, CANDIDATE).await;
    assert!(
        reason.contains("the judge: no member of `orchestrator` can be used")
            && reason.contains("claude/claude-sonnet-4-5"),
        "{reason}"
    );

    // When: the chain goes on to a member that can.
    let fallback = "\n[eval.judge]\nmodels = [{ route = \"sdk\" }, { route = \"orchestrator\" }]\n";
    write_config(&fixture, &format!("{CONFIG}{NOT_SIGNED_IN}{fallback}"));

    // Then: it starts.
    starts(&fixture).await;
}

#[tokio::test]
async fn the_simulator_and_the_judge_are_checked_on_the_users_own_configuration() {
    for (section, who) in [
        ("eval.user_simulator", "the user simulator"),
        ("eval.judge", "the judge"),
    ] {
        // Given: that role bound to a route that does not exist.
        let binding = format!("\n[{section}]\nmodels = [{{ route = \"missing\" }}]\n");
        let fixture = configured(&format!("{ROUTED}{binding}")).await;

        // When / Then: the start names it.
        let reason = refused(&fixture, CANDIDATE).await;
        assert!(
            reason.contains(who) && reason.contains("missing"),
            "{reason}"
        );
    }
}

#[tokio::test]
async fn a_second_sample_whose_comparison_is_invalid_refuses_the_whole_start() {
    // Given: a role profile that replaces the agents, and a second sample whose
    // project selects it, so the candidate changes nothing there.
    let profile = "\n[role_profiles.frozen.routing.routes]\nworker = [{ profile = \"main\", model = \"gpt-test\" }]\n";
    let fixture = configured(&format!("{ROUTED}{profile}")).await;
    let app = fixture.project().join("app");
    std::fs::create_dir_all(app.join(".agents/evorch")).unwrap();
    std::fs::write(
        app.join(".agents/evorch/config.toml"),
        "role_profile = 'frozen'\n",
    )
    .unwrap();
    fixture.recorded.conversation("thread-2", &app).await;
    fixture.pin("thread-2", "slow").await;

    // When: both are evaluated.
    let result = fixture
        .call_in_run(
            "eval_start",
            json!({
                "thread_id": "thread-1",
                "candidate": CANDIDATE,
                "regression_thread_ids": ["thread-2"],
            }),
        )
        .await;

    // Then: nothing starts.
    assert!(
        result.is_error
            && result.content.contains("thread thread-2's project")
            && result.content.contains("changes nothing"),
        "{}",
        result.content
    );
    assert!(!fixture.user.path().join("eval").exists());
}

#[tokio::test]
async fn a_candidate_with_an_undefined_review_route_fails_at_start() {
    // Given: a configuration whose starting chains all resolve.
    let fixture = configured(ROUTED).await;

    // When: the candidate only binds the final review to a route that does not exist.
    let reason = refused(
        &fixture,
        "[agents.worker]\nreview_models = [{ route = \"missing\" }]\n",
    )
    .await;

    // Then: the reason names the review chain.
    assert!(
        reason.contains("worker.review_models") && reason.contains("missing"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_review_route_retargeted_to_an_unusable_model_fails_at_start() {
    // Given: a final review on its own route.
    let review = "review = [{ profile = \"main\", model = \"gpt-test\" }]\n\n[agents.worker]\nreview_models = [{ route = \"review\" }]\n";
    let fixture = configured(&format!("{ROUTED}{review}")).await;

    // When: the candidate leaves the chain as written and points its route at an
    // image model, next to an ordinary change of the worker.
    let candidate = format!(
        "{CANDIDATE}\n[routing.routes]\nreview = [{{ profile = \"main\", model = \"gpt-image-1\" }}]\n"
    );
    let reason = refused(&fixture, &candidate).await;

    // Then: the review chain is what is refused.
    assert!(
        reason.contains("worker.review_models") && reason.contains("gpt-image-1"),
        "{reason}"
    );
}

#[tokio::test]
async fn an_evaluation_starts_only_for_a_run_of_this_host() {
    // Given: a run the host does not own.
    let fixture = configured(ROUTED).await;
    *fixture.host.run_refusal.lock().unwrap() = Some("not this host's run".into());

    // When / Then: it is refused before any credential is asked for.
    let reason = refused(&fixture, CANDIDATE).await;
    assert_eq!(reason, "not this host's run");
    assert_eq!(fixture.host.model_accesses.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_start_check_composes_from_the_hosts_credentials_and_environment() {
    // Given: a host whose environment holds no API key.
    let fixture = configured(ROUTED).await;
    fixture.host.keyless.store(true, Ordering::SeqCst);

    // When / Then: the configuration cannot be built, and nothing was made.
    let reason = refused(&fixture, CANDIDATE).await;
    assert!(
        reason.contains("its configuration cannot be built"),
        "{reason}"
    );
    assert_eq!(fixture.host.model_accesses.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_evaluation_started_after_a_change_pins_the_new_configuration() {
    // Given: an evaluation that is running.
    let fixture = Fixture::new();
    fixture.with_routes();
    for thread in ["slow-1", "slow-2"] {
        fixture.thread(thread).await;
        fixture.pin(thread, "slow").await;
    }
    let start = async |thread: &str| {
        let value = started(
            &fixture
                .call_in_run(
                    "eval_start",
                    json!({"thread_id": thread, "candidate": CANDIDATE, "repeat": 1}),
                )
                .await,
        );
        let dir = PathBuf::from(value["evaluations"][0]["dir"].as_str().unwrap());
        fixture
            .service
            .pending_runs()
            .peek(dir.file_name().unwrap().to_str().unwrap())
            .expect("pinned for its job")
    };
    let first = start("slow-1").await;

    // When: the configuration is changed and another evaluation is started.
    write_config(
        &fixture,
        &format!("{CONFIG}{ROUTED}\n[agents.worker.generation]\nmax_tokens = 77\n"),
    );
    let second = start("slow-2").await;

    // Then: the new one holds the new configuration, each with its own approval.
    assert_eq!(first.baseline.agents.worker.generation.max_tokens, None);
    assert_eq!(
        second.baseline.agents.worker.generation.max_tokens,
        Some(77)
    );
    assert_eq!(second.user.agents.worker.generation.max_tokens, Some(77));
    assert_ne!(first.digest, second.digest);
    fixture.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_approval_follows_the_simulators_binding_when_both_sides_hide_it() {
    // Given: a common overlay that fixes the worker on both sides, with the
    // simulator inheriting the user's own worker binding.
    let worker = |temperature: &str| {
        format!("{ROUTED}\n[agents.worker.generation]\ntemperature = {temperature}\n")
    };
    let fixture = configured(&worker("0.1")).await;
    let common = "[agents.worker.generation]\ntemperature = 0.5\n";
    let inputs = || {
        let overlay = |text: &str| Overlay {
            text: text.into(),
            value: toml::from_str(text).unwrap(),
        };
        crate::pins::collect(
            Some(fixture.user.path()),
            fixture.user.path(),
            None,
            Some(&overlay(common)),
            Some(&overlay(CANDIDATE)),
        )
        .unwrap()
    };
    let (inputs_before, (_, before)) = (
        inputs(),
        started_cost_and_digest(&fixture, Some(common)).await,
    );

    // When: only the user's own worker binding changes.
    write_config(&fixture, &format!("{CONFIG}{}", worker("0.3")));
    let (inputs_after, (_, after)) = (
        inputs(),
        started_cost_and_digest(&fixture, Some(common)).await,
    );

    // Then: the two sides hash alike, and the approval does not.
    assert_eq!(inputs_before, inputs_after);
    assert_ne!(before, after);
}
