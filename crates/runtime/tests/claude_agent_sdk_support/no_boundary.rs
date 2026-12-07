//! 6b-I I-2: what "the host opened no boundary" means for a run, observed the same way by every
//! negative that claims it (a slash command, a checkpoint-looking text, the CLI's own automatic
//! compaction). The run's record is read from the product's own places: the copy's binding, the
//! store's checkpoints and the events of a subscriber taken before the input under test.
use super::Rig;
use super::mock::Recorded;
use event_bus::{CompactionEvent, EventKind};
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub fn binding_of(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("binding.json")).unwrap()).unwrap()
}

pub fn stored(rig: &Rig, run: RunId) -> storage::RunContextRecord {
    storage::Database::open(&storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    })
    .unwrap()
    .run_context(&run.to_string())
    .unwrap()
    .unwrap()
}

pub fn stored_messages(rig: &Rig, run: RunId) -> Vec<Value> {
    serde_json::from_str(&stored(rig, run).messages_json).unwrap()
}

pub fn stored_checkpoints(rig: &Rig, run: RunId) -> Vec<Value> {
    serde_json::from_str(&stored(rig, run).checkpoints_json).unwrap()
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
        assert_eq!(staged(&self.copy), self.staged, "{label}: staged sessions");
        assert_eq!(
            stored_checkpoints(rig, self.run),
            self.checkpoints,
            "{label}: the stored checkpoints"
        );
        assert_eq!(sdk::live_sessions(), 1, "{label}: one live session");
    }
}
