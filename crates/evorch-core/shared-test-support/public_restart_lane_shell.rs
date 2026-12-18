use super::*;
use std::io::{Read, Write};

const SHELL_CALL: &str = "child-shell";
const POLL_CALL: &str = "child-shell-poll";
const JOB: &str = "job-0";

pub(super) fn scripts(env: &IsolatedEnv, gate: &ResponseGate) -> Vec<ScriptedResponse> {
    let quote = |file: &str| {
        format!(
            "'{}'",
            env.project_dir()
                .join(file)
                .display()
                .to_string()
                .replace('\'', "'\\''")
        )
    };
    for fifo in ["shell-entered", "shell-held"] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(env.project_dir().join(fifo))
                .status()
                .unwrap()
                .success()
        );
    }
    vec![
        tool(
            SHELL_CALL,
            "shell",
            json!({
                "command": format!("printf 'effect\\n' >> {}; printf 'entered\\n' > {}; read value < {}", quote("effects"), quote("shell-entered"), quote("shell-held")),
                "yield_ms": 0
            }),
        ),
        tool(POLL_CALL, "shell", json!({"action":"poll", "job_id":JOB})).with_gate(gate.clone()),
        text("child-after"),
    ]
}

pub(crate) fn trust(env: &IsolatedEnv) {
    let path = env.config_dir().join("sidebar.json");
    let mut sidebar: workspace_state::SidebarState =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    sidebar
        .set_project_trust(
            &workspace_state::ProjectId::new("p"),
            workspace_state::TrustState::Approved,
        )
        .unwrap();
    std::fs::write(path, serde_json::to_vec(&sidebar).unwrap()).unwrap();
}

pub(super) fn wait_for_entry(env: &IsolatedEnv, worker: &MockProvider) {
    let requests = worker.chat_requests();
    let started = results(&requests[1].body, SHELL_CALL);
    assert_eq!(started.len(), 1);
    assert!(
        started[0].starts_with(&format!("shell job: {JOB}\nstatus: running")),
        "{started:?}"
    );
    let mut arrived = [0; 8];
    std::fs::File::open(env.project_dir().join("shell-entered"))
        .unwrap()
        .read_exact(&mut arrived)
        .unwrap();
    assert_eq!(&arrived, b"entered\n");
}

pub(super) fn release(env: &IsolatedEnv) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(env.project_dir().join("shell-held"))
        .unwrap()
        .write_all(b"continue\n")
        .unwrap();
}

fn results<'a>(request: &'a Value, call: &str) -> Vec<&'a str> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool" && m["tool_call_id"] == call)
        .map(|m| m["content"].as_str().unwrap())
        .collect()
}

pub(super) fn assert_delivery(
    env: &IsolatedEnv,
    [lead, lane, worker]: [&MockProvider; 3],
    [root, lane_run, child]: [&str; 3],
) {
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: env.config_dir().join("evorch-events.db"),
        ..Default::default()
    })
    .unwrap();
    let manifest = db.recovery_manifests().unwrap();
    // The successor's own clean stop captures its graph again; the first stop's capture (the
    // oldest core epoch) is the one whose wait this checks.
    let first_epoch = db
        .restart_transactions()
        .unwrap()
        .iter()
        .map(|restart| restart.metadata.old_epoch)
        .min()
        .expect("the first stop's restart");
    let parent = manifest
        .into_iter()
        .filter(|loaded| {
            db.restart_for_manifest(&loaded.manifest_id)
                .unwrap()
                .is_some_and(|restart| restart.metadata.old_epoch == first_epoch)
        })
        .filter_map(|m| m.record.ok())
        .flat_map(|r| r.members)
        .map(|m| {
            serde_json::from_str::<runtime::quiesce::RunRecoveryRecord>(&m.record_json).unwrap()
        })
        .find(|r| r.run_id.to_string() == lane_run)
        .expect("captured lane's original wait");
    let [wait] = parent.waits.as_slice() else {
        panic!("expected one captured wait: {:?}", parent.waits);
    };
    assert_eq!(wait.tool_call_id, CHILD_CALL);
    assert_eq!(wait.targets.len(), 1);
    assert_eq!(wait.targets[0].to_string(), child);
    let worker = worker.chat_requests();
    let start = results(&worker[1].body, SHELL_CALL);
    assert_eq!(start.len(), 1);
    assert_eq!(results(&worker[2].body, SHELL_CALL), start);
    let completion = results(&worker[2].body, POLL_CALL);
    assert_eq!(completion.len(), 1);
    // Start and poll must describe the same original handle and no replayed
    // shell start. The live blocker was also bound to the original child.
    assert_eq!(start[0].lines().next(), completion[0].lines().next());
    assert!(
        completion[0].starts_with(&format!("shell job: {JOB}\nstatus: completed")),
        "{completion:?}"
    );
    assert_eq!(
        std::fs::read_to_string(env.project_dir().join("effects")).unwrap(),
        "effect\n"
    );
    let lane = lane.chat_requests();
    assert_eq!(results(&lane[1].body, CHILD_CALL).len(), 1);
    assert_eq!(results(&lane[2].body, "restored-report").len(), 1);
    let lead = lead.chat_requests();
    let lead_messages = lead.last().unwrap().body["messages"].as_array().unwrap();
    assert_eq!(
        lead_messages
            .iter()
            .filter(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("ready after graph recovery"))
            })
            .count(),
        1,
        "the lane report reached the lead exactly once"
    );

    let read_only = rusqlite::Connection::open_with_flags(
        env.config_dir().join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut requests = read_only
        .prepare(
            "SELECT input_tokens, cache_read_tokens FROM usage_requests
            WHERE run_id=?1 ORDER BY at_ns, rowid",
        )
        .unwrap();
    for run in [root, lane_run, child] {
        let usage = requests
            .query_map([run], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(usage.len() >= 3, "{run}: {usage:?}");
        for pair in usage.windows(2) {
            assert!(pair[0].0 > 0);
            assert_eq!(pair[1].1, pair[0].0, "{run}: {usage:?}");
        }
    }
}
