//! 6b-I I-2: what "the host opened no boundary" means for a run, observed the same way by every
//! negative that claims it (a slash command, a checkpoint-looking text, the CLI's own automatic
//! compaction). The run's record is read from the product's own places: the copy's binding, the
//! store's checkpoints and the events of a subscriber taken before the input under test.
use super::Rig;
use super::mock::Recorded;
use event_bus::{CompactionEvent, EventKind};
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use runtime::restore::RunRestoreDescriptor;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub fn binding_of(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("binding.json")).unwrap()).unwrap()
}

pub fn stored(rig: &Rig, run: RunId) -> storage::RunContextRecord {
    rig.read_db(|db| db.run_context(&run.to_string()))
        .unwrap()
        .unwrap()
}

/// Writes the saved record of `run` again with its descriptor changed by `edit` and nothing else:
/// the sidecar keeps the status and map read, and the revision advances by one under the store's
/// own compare-and-swap, as a save of the runtime does. Returns the descriptor now stored.
pub fn resave_descriptor(
    rig: &Rig,
    run: RunId,
    edit: impl FnOnce(&mut RunRestoreDescriptor),
) -> RunRestoreDescriptor {
    let id = run.to_string();
    let read = || {
        rig.read_db(|db| {
            (
                db.snapshot_bundle(&id).unwrap().unwrap(),
                db.thread_of_run(&id).unwrap(),
            )
        })
    };
    let (before, binding) = read();
    let sidecar = before
        .provenance
        .clone()
        .expect("the snapshot has provenance");
    let mut record = before.record.clone();
    let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    edit(&mut descriptor);
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    rig.db
        .as_ref()
        .expect("a rig with storage")
        .handle()
        .save_snapshot_bundle(&storage::thread_index::SnapshotWrite {
            record,
            expected_snapshot_revision: Some(before.snapshot_revision),
            binding: binding.clone(),
            status: sidecar.status.clone(),
            map: sidecar.map.clone(),
        })
        .unwrap();
    let (after, bound) = read();
    assert_eq!(bound, binding, "the thread binding");
    assert_eq!(after.snapshot_revision, before.snapshot_revision + 1);
    let written = after.provenance.expect("the sidecar is kept");
    assert_eq!(written.status, sidecar.status);
    assert_eq!(written.map, sidecar.map);
    assert_eq!(written.snapshot_sha256, sidecar.snapshot_sha256);
    let (old, new) = (before.record, after.record);
    assert_eq!(new.messages_json, old.messages_json);
    assert_eq!(new.checkpoints_json, old.checkpoints_json);
    assert_eq!(new.host_inputs_json, old.host_inputs_json);
    assert_eq!(new.terminal_phase, old.terminal_phase);
    assert_eq!(new.restorable, old.restorable);
    serde_json::from_str(&new.config_json).unwrap()
}

/// [`resave_descriptor`] that, when `marked`, names the run's last call as a batch restored
/// without proof (#2358), and saves the record unchanged otherwise.
pub fn resave_with_batch_mark(rig: &Rig, run: RunId, marked: bool) {
    let call = stored_messages(rig, run)
        .iter()
        .rev()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_use")
        .and_then(|block| block["id"].as_str())
        .expect("the history holds a call")
        .to_owned();
    let stored = resave_descriptor(rig, run, |descriptor| {
        if marked {
            descriptor.sdk_batch_return_unknown = Some(vec![call]);
        }
    });
    assert_eq!(stored.sdk_batch_return_unknown.is_some(), marked);
}

pub fn stored_messages(rig: &Rig, run: RunId) -> Vec<Value> {
    serde_json::from_str(&stored(rig, run).messages_json).unwrap()
}

pub fn stored_checkpoints(rig: &Rig, run: RunId) -> Vec<Value> {
    serde_json::from_str(&stored(rig, run).checkpoints_json).unwrap()
}

/// Whether the saved record of `run` holds its non-human recovery allowance as used.
pub fn allowance_used(rig: &Rig, run: RunId) -> bool {
    serde_json::from_str::<RunRestoreDescriptor>(&stored(rig, run).config_json)
        .unwrap()
        .sdk_unattended_boundary
}

/// The call IDs of the `ToolStarted` events among `events`, in order.
pub fn tool_started(events: &[event_bus::Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Tool(event_bus::ToolEvent::ToolStarted { call_id, .. }) => {
                Some(call_id.clone())
            }
            _ => None,
        })
        .collect()
}

/// The names of the directories under the copy's `stage/` (the sessions the run staged).
fn staged(copy: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(copy.join("stage"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The session ID a request names as its owner (`metadata.user_id`, a JSON text).
pub fn owner_of(request: &Recorded) -> String {
    let identity: Value = serde_json::from_str(
        request.body["metadata"]["user_id"]
            .as_str()
            .expect("a text"),
    )
    .expect("the user ID is a JSON object");
    identity["session_id"]
        .as_str()
        .expect("a session")
        .to_owned()
}

/// Every request of `requests` is the one session's.
pub fn assert_one_session(requests: &[Recorded], session: &str) {
    for (ordinal, request) in requests.iter().enumerate() {
        assert_eq!(owner_of(request), session, "request {ordinal}");
    }
}

/// The record of an unfinished boundary: `intent.json` (written before any candidate starts or
/// checkpoint is made) and the binding's `awaiting` (a first request owed to a new session).
/// A run that is not in a boundary has neither.
pub fn assert_no_open_boundary(copy: &Path, label: &str) {
    let intent = copy.join("intent.json");
    assert!(
        !intent.exists(),
        "{label}: an intent is on record: {}",
        std::fs::read_to_string(&intent).unwrap_or_default()
    );
    let binding = binding_of(copy);
    assert!(
        binding["awaiting"].is_null(),
        "{label}: the run awaits a first request: {}",
        binding["awaiting"]
    );
}

/// Every string of a JSON value, keys included, unescaped.
pub fn strings_of<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| strings_of(item, out)),
        Value::Object(map) => {
            for (key, item) in map {
                out.push(key);
                strings_of(item, out);
            }
        }
        _ => {}
    }
}

/// The run as it stood before the input under test.
pub struct Anchor {
    run: RunId,
    copy: PathBuf,
    binding: Value,
    staged: Vec<String>,
    checkpoints: Vec<Value>,
}

impl Anchor {
    /// Reads the run of `rig` (a rig with a run store) while it waits.
    pub fn take(rig: &Rig, run: RunId) -> Self {
        let copy = rig.copy_of(run).expect("the run holds a session copy");
        let binding = binding_of(&copy);
        assert!(binding["session_id"].is_string(), "{binding}");
        assert!(binding["transition"].is_null(), "{binding}");
        assert_eq!(binding["pending"], serde_json::json!([]), "{binding}");
        assert_no_open_boundary(&copy, "before the input");
        Self {
            run,
            staged: staged(&copy),
            checkpoints: stored_checkpoints(rig, run),
            copy,
            binding,
        }
    }

    pub fn session(&self) -> &str {
        self.binding["session_id"].as_str().unwrap()
    }

    pub fn checkpoints(&self) -> &[Value] {
        &self.checkpoints
    }

    /// Nothing the host does to open a boundary happened, observed now and before the run is
    /// released: `events` are the ones of a subscriber taken before the input and drained with
    /// its lag (none lost), whose tool starts are exactly `tools`. The session, its record, the
    /// sessions staged and the stored checkpoints are the ones of the anchor, the host emitted no
    /// compaction and no boundary notice, and the one session is alive.
    pub fn assert_unchanged(
        &self,
        rig: &Rig,
        (events, lag): &(Vec<event_bus::Event>, u64),
        tools: &[String],
        label: &str,
    ) {
        assert_eq!(*lag, 0, "{label}: no event was missed");
        assert_eq!(tool_started(events), tools, "{label}: the calls started");
        for event in events {
            match &event.kind {
                EventKind::Compaction(CompactionEvent::Compacted { checkpoint_id, .. }) => {
                    panic!("{label}: a checkpoint {checkpoint_id} was made")
                }
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code
                        == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY =>
                {
                    panic!("{label}: a boundary was announced: {}", diagnostic.detail)
                }
                _ => {}
            }
        }
        let binding = binding_of(&self.copy);
        for key in ["session_id", "home", "run_id"] {
            assert_eq!(binding[key], self.binding[key], "{label}: binding.{key}");
        }
        assert!(binding["transition"].is_null(), "{label}: {binding}");
        assert_eq!(binding["pending"], serde_json::json!([]), "{label}");
        assert_no_open_boundary(&self.copy, label);
        assert_eq!(staged(&self.copy), self.staged, "{label}: staged sessions");
        assert_eq!(
            stored_checkpoints(rig, self.run),
            self.checkpoints,
            "{label}: the stored checkpoints"
        );
        assert_eq!(sdk::live_sessions(), 1, "{label}: one live session");
    }
}

/// A recorded request with `body` as its whole body, for the checks' own tests.
pub fn recorded_body(body: Value) -> Recorded {
    Recorded {
        tools: Vec::new(),
        model: "m".into(),
        message_count: 1,
        tool_results: Vec::new(),
        last_is_tool_result: false,
        last_user_text: String::new(),
        body,
        prompt_bytes: 0,
        cached_bytes: 0,
        cli_system_entries: Vec::new(),
    }
}
