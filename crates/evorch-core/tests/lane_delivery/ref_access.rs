//! A reference a lane reports is a claim (S8): storing it, listing it, delivering it to the lead,
//! reading it back on the screen and closing the lane open, stat, fetch and run nothing it names.
//!
//! The production core runs in a child process under `strace -f`, so the proof is the system
//! calls the whole process made, not what the code is expected to do. The same child makes the
//! same calls on control targets afterwards: a trace that shows them proves the recording sees
//! file and network access of every thread of the process, including `stat` and `canonicalize`.
use super::*;
use std::net::{Ipv4Addr, TcpListener};
use std::process::{Command as Process, Stdio};
use workbench_protocol::namespaces::questions::QuestionGroupContextQuery;
use workbench_protocol::namespaces::{QuestionsQuery, QuestionsReply};
use workbench_protocol::{RefResolution, RefUnavailableReason, ReportRefView};

const PROBE_ENV: &str = "EVORCH_REF_PROBE";
const INNER: &str = "ref_access::the_traced_lane_flow";

/// What the child needs to know, as JSON in [`PROBE_ENV`].
fn probe(refs: &serde_json::Value, ctl_port: u16, control: &[std::path::PathBuf; 3]) -> String {
    serde_json::json!({"refs": refs, "ctl_port": ctl_port, "control": control}).to_string()
}

/// Reads one thing a traced line says about `port`: a `connect(` to `htons(port)`.
fn connects_to(trace: &str, port: u16) -> bool {
    let needle = format!("htons({port})");
    trace
        .lines()
        .any(|line| line.contains("connect(") && line.contains(&needle))
}

/// A `connect(` to an internet address that is not this machine's loopback.
fn connects_beyond_loopback(trace: &str) -> Option<&str> {
    trace.lines().find(|line| {
        line.contains("connect(")
            && (line.contains("AF_INET,") || line.contains("AF_INET6,"))
            && !line.contains("inet_addr(\"127.0.0.1\")")
            && !line.contains("\"::1\"")
    })
}

#[test]
fn a_reported_reference_is_never_opened_statted_fetched_or_run() {
    if std::env::var_os(PROBE_ENV).is_some() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // A token no other path or address of the process can contain by chance.
    let pid = u128::from(std::process::id());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let token = format!("{pid:x}{nanos:x}");
    let artifact_hex = format!("{:032x}", (pid << 96) | nanos);
    let ref_dir = dir.path().join(format!("ref-{token}"));
    std::fs::create_dir(&ref_dir).unwrap();
    let absolute = ref_dir.join("out.bin");
    std::fs::write(&absolute, b"reference").unwrap();
    std::fs::write(ref_dir.join("rel.bin"), b"reference").unwrap();

    let ref_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let ctl_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    ref_listener.set_nonblocking(true).unwrap();
    ctl_listener.set_nonblocking(true).unwrap();
    let ref_port = ref_listener.local_addr().unwrap().port();
    let ctl_port = ctl_listener.local_addr().unwrap().port();

    let control = ["meta", "canon", "exists"].map(|name| {
        let path = dir.path().join(format!("{name}-{token}"));
        std::fs::write(&path, b"control").unwrap();
        path
    });
    let refs = serde_json::json!([
        {"kind": "path", "path": absolute},
        {"kind": "path", "path": format!("ref-{token}/rel.bin")},
        {"kind": "artifact", "id": format!("artifact-{artifact_hex}")},
        {"kind": "pull_request", "repo": "ref-owner/ref-repo", "number": 7},
        {"kind": "url", "url": format!("http://127.0.0.1:{ref_port}/ref-{token}")},
    ]);

    let trace_path = dir.path().join("trace.txt");
    let exe = std::env::current_exe().unwrap();
    // The child stays in this test's process group: a hung child is ended with the test by the
    // runner's own termination, not by a deadline written here.
    let status = Process::new("strace")
        .args(["-f", "-qq", "-s", "8", "-e", "trace=%file,%network", "-o"])
        .arg(&trace_path)
        .arg(exe)
        .args(["--exact", INNER, "--nocapture", "--test-threads=1"])
        .env(PROBE_ENV, probe(&refs, ctl_port, &control))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .expect("strace must be installed to run this test");
    assert!(status.success(), "the traced core flow failed: {status}");
    let trace = std::fs::read_to_string(&trace_path).unwrap();
    assert!(
        trace.lines().count() > 100,
        "the recording is empty: ptrace is not available here"
    );

    // The core did its work: it ran the lane flow, which the trace of the control calls shows too.
    for name in ["meta", "canon", "exists"] {
        assert!(
            trace.contains(&format!("{name}-{token}")),
            "the control {name} access is missing: the trace does not see every thread"
        );
    }
    assert!(
        connects_to(&trace, ctl_port),
        "the control connection is missing from the trace"
    );
    ctl_listener
        .accept()
        .expect("the control listener took the connection the child made");

    // What the references name was never touched.
    assert!(
        !trace.contains(&format!("ref-{token}")),
        "a reference path was accessed:\n{}",
        trace
            .lines()
            .filter(|line| line.contains(&format!("ref-{token}")))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        !trace.contains(&artifact_hex),
        "a reference artifact was looked up on disk"
    );
    assert!(
        !connects_to(&trace, ref_port),
        "the url reference was connected to"
    );
    assert_eq!(connects_beyond_loopback(&trace), None);
    let accepted = ref_listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the url reference listener saw a connection: {accepted:?}"
    );
}

/// The child half: the production core through the paths that show a report's references.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_traced_lane_flow() {
    let Ok(probe) = std::env::var(PROBE_ENV) else {
        return;
    };
    let probe: serde_json::Value = serde_json::from_str(&probe).unwrap();
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "ref-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;

    core.script(
        lane.root_run_id,
        tool(
            "report",
            "lane_report",
            serde_json::json!({"status": "ready", "summary": REPORT, "artifact_refs": probe["refs"]}),
        ),
        "report the milestone",
    );
    completed(&mut core, "report").await;
    core.drive(LEAD).await;

    // The lead lists the lanes: the model-facing view of the report and its references.
    core.script(
        lead,
        tool("list", "lane_list", serde_json::json!({})),
        "list the lanes",
    );
    completed(&mut core, "list").await;
    assert!(core.saw(lead, REPORT), "the lead received the report");

    // The lane root asks and its lead hands the question to the person, so that the question's
    // context shows the report too.
    core.script(
        lane.root_run_id,
        tool(
            "ask",
            "ask_user",
            serde_json::json!({"title": "Which way?", "questions": [{"heading": "Scope", "body": "Which way?", "blocking": false}]}),
        ),
        "ask",
    );
    completed(&mut core, "ask").await;
    let asked = loop {
        if let Some(asked) = core.questions.first() {
            break asked.clone();
        }
        core.next_event().await;
    };
    core.script(
        lead,
        tool(
            "route",
            "lane_answer",
            serde_json::json!({
                "group_id": asked.group_id,
                "management_revision": asked.management_revision.unwrap(),
                "routing_revision": asked.routing_revision,
                "operation_id": "route",
                "action": {"kind": "route_to_user", "note": "your call"},
            }),
        ),
        "route the question",
    );
    completed(&mut core, "route").await;

    // The screen reads the lane, the question's context and the close dialog, and a person
    // closes it. Both reads resolve the references: the unindexed artifact stops at the
    // database, and the pull request is read from it alone.
    let resolved = |refs: &[ReportRefView]| {
        refs.iter()
            .map(|reference| match &reference.resolution {
                None => None,
                Some(RefResolution::Unavailable { reason }) => Some(*reason),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>()
    };
    let expected = [
        None,
        None,
        Some(RefUnavailableReason::NotFound),
        Some(RefUnavailableReason::Unlinked),
        None,
    ];
    let detail = core.lane_detail(&lane.lane_id);
    assert_eq!(
        resolved(&detail.latest_report.unwrap().artifact_refs),
        expected
    );
    let QueryReply::Questions(QuestionsReply::GroupContext(context)) = core.query(
        "context",
        Query::Questions(QuestionsQuery::GetQuestionGroupContext(
            QuestionGroupContextQuery {
                thread: ThreadId::new(&lane.thread_id).unwrap(),
                group_id: QuestionGroupId::new(&asked.group_id).unwrap(),
            },
        )),
    ) else {
        panic!("a group context was expected");
    };
    assert_eq!(resolved(&context.reports[0].refs), expected);
    core.close_by_hand(&lane.lane_id, "close-ref-lane");

    // The same calls on control targets, from another thread of the same process.
    let control: Vec<std::path::PathBuf> =
        serde_json::from_value(probe["control"].clone()).unwrap();
    let ctl_port = probe["ctl_port"].as_u64().unwrap() as u16;
    tokio::task::spawn_blocking(move || {
        std::fs::metadata(&control[0]).unwrap();
        std::fs::canonicalize(&control[1]).unwrap();
        assert!(control[2].exists());
        std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, ctl_port)).unwrap();
    })
    .await
    .unwrap();
    core.boot.shutdown().await.unwrap();
}

/// Waits for the tool call `call_id` to complete without error.
async fn completed(core: &mut Core, call_id: &str) {
    loop {
        if let EventKind::Tool(ToolEvent::ToolCompleted {
            call_id: done,
            is_error,
            output,
            ..
        }) = core.next_event().await.kind
            && done == call_id
        {
            assert!(!is_error, "{call_id} failed: {output:?}");
            return;
        }
    }
}
